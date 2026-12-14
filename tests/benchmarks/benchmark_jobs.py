"""Plan independent benchmark jobs and merge their complete, validated results."""

import argparse
import hashlib
import json
import math
import os
import time
from pathlib import Path
import shlex
import subprocess
import sys

import yaml

from compare_local import comparison_failed, summary


def estimated_seconds(spec):
    config = yaml.safe_load(spec.read_text())
    client = config['clientconfig']
    if isinstance(client, list):
        client = {key: value for entry in client for key, value in entry.items()}
    if client['tool'] == 'memtier_benchmark':
        arguments = shlex.split(client['arguments'])
        return 2 * float(arguments[arguments.index('--test-time') + 1])
    parameters = client['parameters']
    if isinstance(parameters, list):
        parameters = {key: value for entry in parameters for key, value in entry.items()}
    # Floors are only initial scheduling estimates, not thresholds for this host.
    rates = [rule['ge']['$.Tests.Overall.rps'] for rule in config.get('kpis', [])
             if '$.Tests.Overall.rps' in rule.get('ge', {})]
    rate = float(rates[0]) if rates else 100_000
    return 2 * float(parameters['requests']) / rate


def make_plan(source, count):
    if count < 1:
        raise ValueError('Shard count must be positive')
    specs = sorted(path for path in source.glob('*.yml') if path.name != 'defaults.yml')
    if len(specs) < count:
        raise ValueError('Each shard must have at least one test')
    weights = {spec.name: estimated_seconds(spec) for spec in specs}
    shards = [[] for _ in range(count)]
    totals = [0.0] * count
    for name in sorted(weights, key=lambda name: (-weights[name], name)):
        index = min(range(count), key=lambda index: totals[index])
        shards[index].append(name)
        totals[index] += weights[name]
    return {'shards': shards, 'estimated_seconds': totals}


def merge_results(plan, root, report_only_regressions=False):
    labels = plan.get('labels', ['baseline', 'pr'])
    combined = {'modules': plan['modules'], 'redis': plan.get('redis'), 'benchmarks': {}}
    if 'revisions' in plan:
        combined['revisions'] = plan['revisions']
    issues = []
    for index, names in enumerate(plan['shards']):
        path = root / f'shard-{index}' / 'comparison.json'
        data = {}
        try:
            data = json.loads(path.read_text())
            if not isinstance(data, dict):
                raise ValueError('Invalid shard object')
            if data['modules'] != plan['modules']:
                raise ValueError('Binaries differ from the build job')
            if 'revisions' in plan and data.get('revisions') != plan['revisions']:
                raise ValueError('Revisions differ from the build job')
            version = data.get('redis')
            if not isinstance(version, str) or not version:
                raise ValueError('Missing Redis version')
            if combined['redis'] is not None and version != combined['redis']:
                raise ValueError('Redis versions differ between jobs')
            if not isinstance(data['benchmarks'], dict):
                raise ValueError('Invalid benchmarks object')
            expected = {Path(name).stem for name in names}
            unexpected = set(data['benchmarks']) - expected
            if unexpected:
                raise ValueError(f'Unexpected benchmarks: {sorted(unexpected)}')
            combined['redis'] = version
        except (OSError, ValueError, KeyError, TypeError) as error:
            issues.append(f'Shard {index}: {error}')
            benchmarks = data.get('benchmarks', {}) if isinstance(data, dict) else {}
            # Preserve diagnostics, but never accept measurements from an invalid shard.
            data = {'benchmarks': {
                name: {
                    label: {'error': value['error']} if isinstance(value, dict) and 'error' in value
                    else {'error': f'Unverified result in shard {index}: {error}'}
                    for label, value in pair.items()
                }
                for name, pair in (benchmarks.items() if isinstance(benchmarks, dict) else [])
                if isinstance(pair, dict)
            }}
        for name in names:
            name = Path(name).stem
            if name in combined['benchmarks']:
                raise ValueError(f'Duplicate assignment: {name}')
            pair = data['benchmarks'].get(name, {})
            if not isinstance(pair, dict):
                pair = {}
            checked = {}
            for label in labels:
                value = pair.get(label)
                if not isinstance(value, dict):
                    value = {'error': f'Missing {label} result in shard {index}'}
                elif 'error' not in value and not (label == labels[0] and isinstance(value.get('skipped'), str)):
                    rate = value.get('ops_per_sec')
                    if type(rate) not in (int, float) or not math.isfinite(rate) or rate <= 0:
                        value = {'error': f'Invalid measurements in shard {index}'}
                checked[label] = value
            combined['benchmarks'][name] = checked
    combined['benchmarks'] = dict(sorted(combined['benchmarks'].items()))
    combined['merge_errors'] = issues
    failed = bool(issues) or any(comparison_failed(pair, *labels, report_only_regressions=report_only_regressions)
                                 for pair in combined['benchmarks'].values())
    return combined, failed



def publish_results(plan, results, source):
    """Publish final AWS throughput using the legacy Grafana series and indexes."""
    import redis
    from redisbench_admin.run.redistimeseries import prepare_timeseries_dict, update_secondary_result_keys
    from redisbench_admin.utils.remote import push_data_to_redistimeseries

    if results.get('merge_errors'):
        raise ValueError('Refusing to publish results with invalid or missing shards')
    if results['modules'] != plan['modules'] or results['revisions'] != plan['revisions']:
        raise ValueError('Publication results do not match the build plan')
    publication = plan['publication']
    timestamp = publication['timestamp_ms']
    with redis.Redis(host=os.environ['PERFORMANCE_RTS_HOST'],
                     port=int(os.environ['PERFORMANCE_RTS_PORT']),
                     password=os.environ['PERFORMANCE_RTS_AUTH'],
                     socket_connect_timeout=10, socket_timeout=30) as connection:
        connection.ping()
        for name, pair in results['benchmarks'].items():
            if any('error' in value or 'skipped' in value for value in pair.values()):
                print(f'Skipping publication of failed or skipped benchmark: {name}', flush=True)
                continue
            config = yaml.safe_load((source / f'{name}.yml').read_text())
            client = config['clientconfig']
            if isinstance(client, list):
                client = {key: value for entry in client for key, value in entry.items()}
            for label in plan['labels']:
                value = pair[label]
                rate = value['ops_per_sec']
                if not math.isfinite(rate) or rate <= 0:
                    raise ValueError(f'Invalid throughput for {name}: {label}')
                # Preserve the old metric paths, but publish the final median, not an individual retry.
                if client['tool'] == 'memtier_benchmark':
                    raw = {'ALL STATS': {'Totals': {'Ops/sec': rate}}}
                    metric = '$."ALL STATS".*."Ops/sec"'
                else:
                    raw = {'Tests': {'Overall': {'rps': rate}}}
                    metric = '$.Tests.Overall.rps'
                identity = dict(deployment_name='oss-standalone', deployment_type='oss-standalone',
                                test_name=config['name'], tf_github_branch=publication['branches'][label],
                                tf_github_org='RedisJSON', tf_github_repo='RedisJSON',
                                tf_triggering_env='circleci', artifact_version=None)
                series, contexts, _, _, _ = prepare_timeseries_dict(
                    **identity, benchmark_config={}, default_metrics=[metric],
                    exporter_timemetric_path=None, results_dict=raw, datapoints_timestamp=timestamp,
                    tf_github_sha=plan['revisions'][label])
                errors, inserted = push_data_to_redistimeseries(connection, series)
                if errors or not inserted:
                    raise RuntimeError(f'Failed to publish {name}: {label} ({errors} errors)')
                update_secondary_result_keys(
                    **identity, benchmark_duration_seconds=None, dataset_load_duration_seconds=None,
                    build_variant_name=None, metadata_tags={}, rts=connection, running_platform=None,
                    start_time_ms=timestamp, testcase_metric_context_paths=contexts)
                print(f'Published {name}: {label} ({rate} ops/s)', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    plan_parser = commands.add_parser('plan')
    plan_parser.add_argument('--bundle', type=Path, required=True)
    plan_parser.add_argument('--aws', action='store_true', help='Plan the nightly AWS bundle')
    plan_parser.add_argument('--shards', type=int, default=5)
    run_parser = commands.add_parser('run')
    run_parser.add_argument('--bundle', type=Path, required=True)
    run_parser.add_argument('--shard', type=int, required=True)
    run_parser.add_argument('--output', type=Path, required=True)
    merge_parser = commands.add_parser('merge')
    merge_parser.add_argument('--plan', type=Path, required=True)
    merge_parser.add_argument('--results', type=Path, required=True)
    merge_parser.add_argument('--output', type=Path, required=True)
    publish_parser = commands.add_parser('publish')
    publish_parser.add_argument('--plan', type=Path, required=True)
    publish_parser.add_argument('--results', type=Path, required=True)
    publish_parser.add_argument('--benchmarks-dir', type=Path, required=True)
    for command in (run_parser, merge_parser):
        command.add_argument('--report-only-regressions', action='store_true',
                             help='Report regressions without failing; execution errors still fail')
    args = parser.parse_args()
    if args.command == 'plan':
        bundle = args.bundle.resolve()
        source = bundle / 'master/tests/benchmarks' if args.aws else bundle / 'suite'
        plan = make_plan(source, args.shards)
        if args.aws:
            plan['labels'] = ['baseline', 'master']
            plan['publication'] = {
                'timestamp_ms': int(time.time() * 1000),
                'branches': {'baseline': os.environ.get('BASELINE_BRANCH', '').strip() or 'benchmark-baseline',
                             'master': os.environ['GITHUB_REF_NAME']},
            }
            plan['revisions'] = json.loads((bundle / 'revisions.json').read_text())
            modules = {label: bundle / label / 'target/release/librejson.so' for label in plan['labels']}
        else:
            plan['revisions'] = json.loads((bundle / 'benchmark-revisions.json').read_text())
            modules = {label: bundle / f'{label}.so' for label in ('baseline', 'pr')}
            plan['redis'] = subprocess.check_output([str(bundle / 'bin/redis-server'), '--version'], text=True).strip()
        plan['modules'] = {label: hashlib.sha256(path.read_bytes()).hexdigest() for label, path in modules.items()}
        (bundle / 'plan.json').write_text(json.dumps(plan, indent=2) + '\n')
        print(json.dumps(plan, indent=2))
    elif args.command == 'publish':
        publish_results(json.loads(args.plan.read_text()), json.loads(args.results.read_text()),
                        args.benchmarks_dir)
    elif args.command == 'run':
        bundle = args.bundle.resolve()
        plan = json.loads((bundle / 'plan.json').read_text())
        if not 0 <= args.shard < len(plan['shards']):
            parser.error('Invalid shard index')
        names = plan['shards'][args.shard]
        if not names:
            parser.error('Empty shard')
        command = [sys.executable, str(Path(__file__).with_name('compare_local.py')),
                   '--baseline-module', str(bundle / 'baseline.so'),
                   '--candidate-module', str(bundle / 'pr.so'),
                   '--redis-binary', str(bundle / 'bin/redis-server'),
                   '--revisions', str(bundle / 'benchmark-revisions.json'),
                   '--benchmarks-dir', str(bundle / 'suite'), '--output', str(args.output)]
        if args.report_only_regressions:
            command.append('--report-only-regressions')
        for name in names:
            command.extend(['--benchmark', name])
        return subprocess.call(command)
    else:
        plan = json.loads(args.plan.read_text())
        results, failed = merge_results(plan, args.results, args.report_only_regressions)
        args.output.mkdir(parents=True, exist_ok=True)
        (args.output / 'comparison.json').write_text(json.dumps(results, indent=2) + '\n')
        report = summary(results, *plan.get('labels', ['baseline', 'pr']))
        if 'revisions' in results:
            report += '\n' + '\n'.join(f'- {label}: `{sha}`' for label, sha in results['revisions'].items()) + '\n'
        if results['merge_errors']:
            report += '\nMerge errors:\n\n' + '\n'.join(results['merge_errors']) + '\n'
        (args.output / 'summary.md').write_text(report)
        print(report)
        return int(failed)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
