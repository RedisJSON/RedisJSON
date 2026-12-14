"""Run the complete nightly comparison on one dedicated AWS server/client pair."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import time

from redis.client import parse_info
import yaml

from compare_local import check_commands, escape_dataset_unicode, run_pairs, throughput


class RemoteResetError(RuntimeError):
    """Stop the suite if its dedicated remote environment cannot be reset."""


# AWS errors that clear up on their own: no instance capacity, or the benchmark subnet (shared with
# other repos' nightly shards) has no free addresses.
RETRYABLE_AWS_ERRORS = ('InsufficientInstanceCapacity', 'InsufficientFreeAddressesInSubnet')


def provision(state, source, shard=0):
    from python_terraform import Terraform, TerraformCommandError
    from redisbench_admin.utils.remote import fetch_remote_setup_from_config, setup_remote_environment

    # Leave 10 minutes for Terraform to stop, then 5 before GitHub's hard cutoff.
    deadline = time.monotonic() + 90 * 60
    supervisor = str(Path(__file__).with_name('terraform_timeout.py').resolve())

    class ProvisioningTerraform(Terraform):
        def generate_cmd_string(self, cmd, *args, **kwargs):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError('AWS provisioning exceeded its 90-minute retry window')
            return [sys.executable, supervisor, str(remaining),
                    *super().generate_cmd_string(cmd, *args, **kwargs)]

    config = yaml.safe_load((source / 'defaults.yml').read_text())
    directory, _, _ = fetch_remote_setup_from_config(config['remote'])
    # Persist before apply so the always() step can clean up a partial deployment.
    data = {'terraform_dir': directory}
    state.write_text(json.dumps(data))
    organization, repository = os.environ['GITHUB_REPOSITORY'].split('/')
    terraform = ProvisioningTerraform(working_dir=directory)
    while True:
        try:
            result = setup_remote_environment(
                terraform, os.environ['GITHUB_SHA'],
                os.environ['GITHUB_ACTOR'],
                f"redisjson-nightly-{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}-{shard}",
                organization, repository, 'github-actions.nightly-comparison', 21600,
            )
            break
        except TerraformCommandError as error:
            if error.returncode in (124, 137):
                raise TimeoutError(f'Terraform exceeded the provisioning deadline (exit {error.returncode}): '
                                   f'{error.err}') from error
            # python_terraform stores captured stderr in .err, not .stderr.
            reason = next((reason for reason in RETRYABLE_AWS_ERRORS if reason in (error.err or '')), None)
            if reason is None:
                raise
            destroy(state, terraform=terraform)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f'AWS {reason} did not clear within the 90-minute retry window') from error
            delay = min(60, remaining)
            print(f'{reason}: retrying AWS provisioning in {delay:.0f}s; '
                  f'{remaining / 60:.1f} minutes remaining', flush=True)
            time.sleep(delay)
    code, user, server_private, server_public, port, _, client_public = result
    if code:
        raise RuntimeError(f'Terraform apply failed: {code}')
    data.update(user=user, server_private_ip=server_private,
                server_public_ip=server_public, client_public_ip=client_public, port=port)
    state.write_text(json.dumps(data))


def destroy(state, terraform=None):
    if not state.exists():
        return
    from python_terraform import Terraform, IsNotFlagged

    data = json.loads(state.read_text())
    terraform = terraform if terraform is not None else Terraform(working_dir=data['terraform_dir'])
    code, stdout, stderr = terraform.destroy(
        capture_output=True, no_color=IsNotFlagged, force=IsNotFlagged, auto_approve=True,
    )
    if code:
        raise RuntimeError(f'AWS teardown failed: {stdout}\n{stderr}')


def remote_commands(inventory, key, commands, host='server_public_ip'):
    from redisbench_admin.utils.remote import execute_remote_commands

    results = execute_remote_commands(
        inventory[host], inventory['user'], str(key), commands, 22, timeout=30,
    )
    for code, stdout, stderr in results:
        if code:
            raise RuntimeError(f'Remote command failed: {stderr}')
    return [''.join(stdout) for _, stdout, _ in results]


def configure_affinity(output, inventory, key):
    script = Path(__file__).with_name('configure_affinity.py').read_text()
    settings = {}
    for host in ('server', 'client'):
        command = 'sudo -n python3 -c ' + shlex.quote(script) + ' ' + host
        if host == 'client':
            # Resolve in the SSH user's PATH before sudo changes it.
            command += ' "$(command -v redis-benchmark)" "$(command -v memtier_benchmark)"'
        result, = remote_commands(inventory, key, [command], host + '_public_ip')
        settings[host] = json.loads(result)
        (output / 'affinity.json').write_text(json.dumps(settings, indent=2) + '\n')
        print(f"{host} benchmark CPUs: {settings[host]['cpulist']}", flush=True)
    inventory['server_cpulist'] = settings['server']['cpulist']


def run_one(spec, module, directory, datasets, inventory, key, remote_config):
    directory.mkdir(parents=True)
    (directory / 'datasets').symlink_to(datasets, target_is_directory=True)
    # redisbench-admin caches uploads by remote basename, not file contents.
    module_sha = hashlib.sha256(module.read_bytes()).hexdigest()
    module_alias = directory / f'rejson-{module_sha}{module.suffix}'
    module_alias.symlink_to(module.resolve())
    remote_module = '/tmp/' + module_alias.name
    config = yaml.safe_load(spec.read_text())
    config.pop('kpis', None)  # Relative comparison, not the historical AWS floors.
    config['remote'] = remote_config
    dbconfig = config.setdefault('dbconfig', [])
    if isinstance(dbconfig, list):
        dbconfig.append({'configuration-parameters': [{'server-cpulist': inventory['server_cpulist']}]})
    else:
        dbconfig.setdefault('configuration-parameters', {})['server-cpulist'] = inventory['server_cpulist']
    (directory / 'test.yml').write_text(yaml.safe_dump(config, sort_keys=False))
    hosts = ','.join(f'{name}={inventory[name]}' for name in
                     ('server_private_ip', 'server_public_ip', 'client_public_ip'))
    command = [
        'redisbench-admin', 'run-remote', '--test', 'test.yml',
        '--module_path', str(module_alias), '--required-module', 'ReJSON',
        '--inventory', hosts, '--user', inventory['user'], '--private_key', str(key),
        '--db_port', str(inventory['port']), '--keep_env_and_topo',
        '--allowed-envs', 'oss-standalone', '--github_org', 'RedisJSON',
        '--github_repo', 'RedisJSON', '--github_branch', directory.name,
    ]
    env = dict(os.environ, BENCHMARK_REPETITIONS='1', BENCHMARK_RUNNER_GROUP_M_ID='1',
               BENCHMARK_RUNNER_GROUP_TOTAL='1', PUSH_RTS='0', PUSH_S3='',
               PROFILE='0', SKIP_DB_SETUP='0', SKIP_REDIS_SPIN='0')
    cli = f"redis-cli -p {int(inventory['port'])}"
    try:
        with (directory / 'runner.log').open('w') as log:
            try:
                completed = subprocess.run(command, cwd=directory, env=env, stdout=log,
                                           stderr=subprocess.STDOUT, timeout=1800)
            except subprocess.TimeoutExpired as error:
                raise RemoteResetError('Remote client timed out; stopping before another workload') from error
        server, loaded, checksum = remote_commands(inventory, key, [
            f'{cli} --raw INFO server', f'{cli} --json MODULE LIST',
            'sha256sum -- ' + shlex.quote(remote_module),
        ])
        loaded_modules = [entry if isinstance(entry, dict) else dict(zip(entry[::2], entry[1::2]))
                          for entry in json.loads(loaded)]
        if not any(entry.get('name') == 'ReJSON' and entry.get('path') == remote_module
                   for entry in loaded_modules):
            raise ValueError(f'Redis did not load the expected module: {remote_module}')
        if not checksum.split() or checksum.split()[0] != module_sha:
            raise ValueError(f'Remote module SHA256 does not match local build: {remote_module}')
        def command_info(names):
            response, = remote_commands(inventory, key, [
                f'{cli} --json COMMAND INFO ' + shlex.join(names),
            ])
            return json.loads(response)

        check_commands(config, command_info)
        if completed.returncode:
            raise RuntimeError(f'Benchmark exited {completed.returncode}; see {directory / "runner.log"}')
        measurements = {}
        raw = list(directory.glob('*.json'))
        if len(raw) != 1:
            raise ValueError(f'Expected one benchmark result, found {len(raw)}')
        measurements['ops_per_sec'] = throughput(json.loads(raw[0].read_text()))
        measurements['redis_version'] = parse_info(server)['redis_version']
        measurements['module_sha256'] = module_sha
        return measurements
    finally:
        # Dedicated topology owned by this job; reset failure must stop the run.
        try:
            remote_commands(inventory, key, [
                f'if {cli} ping >/dev/null 2>&1; then {cli} shutdown nosave; fi'
            ])
        except Exception as error:
            raise RemoteResetError(f'Cannot reset AWS Redis: {error}') from error
        finally:
            module_alias.unlink(missing_ok=True)


def compare(args):
    source = args.master_dir.resolve() / 'tests/benchmarks'
    modules = {label: root.resolve() / 'target/release/librejson.so'
               for label, root in [('baseline', args.baseline_dir), ('master', args.master_dir)]}
    plan = json.loads(args.plan.read_text()) if args.plan else None
    specs = sorted(path for path in source.glob('*.yml') if path.name != 'defaults.yml')
    if plan:
        if not 0 <= args.shard < len(plan['shards']):
            raise ValueError('Invalid shard index')
        names = plan['shards'][args.shard]
        if not names or any(Path(name).name != name or not (source / name).is_file() for name in names):
            raise ValueError('Invalid or empty shard')
        specs = [source / name for name in names]
    inventory = json.loads(args.state.read_text())
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    datasets = output / 'datasets'
    shutil.copytree(source / 'datasets', datasets)
    for dataset in datasets.rglob('*.json'):
        dataset.write_text(escape_dataset_unicode(dataset.read_text(encoding='utf-8')), encoding='utf-8')
    remote_config = yaml.safe_load((source / 'defaults.yml').read_text())['remote']
    results = {
        'modules': {label: hashlib.sha256(module.read_bytes()).hexdigest() for label, module in modules.items()},
        'revisions': plan['revisions'] if plan else {label: subprocess.check_output(
            ['git', '-C', str(root), 'rev-parse', 'HEAD'], text=True).strip()
            for label, root in [('baseline', args.baseline_dir), ('master', args.master_dir)]},
        'benchmarks': {},
    }
    if plan and results['modules'] != plan['modules']:
        raise ValueError('Binaries differ from the shared build')
    configure_affinity(output, inventory, args.private_key.resolve())
    def run(spec, module, directory):
        value = run_one(spec, module, directory, datasets,
                        inventory, args.private_key.resolve(), remote_config)
        if results.setdefault('redis', value['redis_version']) != value['redis_version']:
            raise ValueError('Redis version changed during comparison')
        return value

    return run_pairs(specs, modules, output, run, results,
                     max_retries=args.max_retries, abort_on=(RemoteResetError,), fixed_pairs=args.pairs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=('provision', 'run', 'destroy'))
    parser.add_argument('--state', type=Path, required=True)
    parser.add_argument('--benchmarks-dir', type=Path)
    parser.add_argument('--private-key', type=Path)
    parser.add_argument('--baseline-dir', type=Path)
    parser.add_argument('--master-dir', type=Path)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--plan', type=Path)
    parser.add_argument('--pairs', type=int, choices=range(1, 5),
                        help='Fixed number of measurement pairs; overrides conditional retries')
    parser.add_argument('--max-retries', type=int, choices=range(4), default=3)
    parser.add_argument('--shard', type=int, default=0)
    args = parser.parse_args()
    required = {'provision': ['benchmarks_dir'], 'run': ['private_key', 'baseline_dir', 'master_dir', 'output'],
                'destroy': []}[args.command]
    if any(getattr(args, name) is None for name in required):
        parser.error(f'{args.command} requires: {", ".join(required)}')
    if args.command == 'provision':
        provision(args.state, args.benchmarks_dir, args.shard)
    elif args.command == 'destroy':
        destroy(args.state)
    else:
        return compare(args)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
