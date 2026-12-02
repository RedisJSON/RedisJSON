"""Debug-only balanced three-way GET comparison on one AWS topology."""

import itertools
import json
import math
from statistics import median


def run_triples(specs, modules, output, run_fn, results, abort_on=()):
    labels = ('baseline', 'plain', 'master')  # master is the aligned #1718 build.
    orders = list(itertools.permutations(labels))
    results['orders'] = orders
    results['complete'] = False
    failed = False
    aborted = False
    lines = ['# Same-host alignment experiment', '',
             'Six rounds per workload; all six execution orders. No conditional retries.',
             'master = aligned #1718; plain = unaligned #1718. Changes are paired medians.', '',
             '| Workload | Baseline ops/s | Unaligned ops/s | Aligned ops/s | Unaligned vs baseline | Aligned vs baseline | Aligned vs unaligned |',
             '|---|---:|---:|---:|---:|---:|---:|']
    for spec in specs:
        rounds = results['benchmarks'][spec.stem] = []
        for index, order in enumerate(orders, 1):
            values = {}
            rounds.append({'order': order, 'values': values})
            for label in order:
                values[label] = {'error': 'Interrupted before completion'}
                try:
                    if aborted:
                        raise RuntimeError('Not run: environment cleanup failed')
                    print(f'Round {index}/6 {spec.name}: {label}', flush=True)
                    value = run_fn(spec, modules[label], output / spec.stem / f'round-{index}' / label)
                    rate = value['ops_per_sec']
                    if not math.isfinite(rate) or rate <= 0:
                        raise ValueError(f'Invalid throughput: {rate}')
                    values[label] = value
                except Exception as error:
                    failed = True
                    aborted = aborted or isinstance(error, abort_on)
                    values[label] = {'error': str(error)}
                    print(f'ERROR: {error}', flush=True)
                finally:
                    (output / 'comparison.json').write_text(json.dumps(results, indent=2) + '\n')
        if any('error' in value for row in rounds for value in row['values'].values()):
            lines.append(f'| {spec.stem} | ERROR | | | | | |')
        else:
            rates = [median(row['values'][label]['ops_per_sec'] for row in rounds) for label in labels]
            changes = [median(100 * (row['values'][after]['ops_per_sec'] /
                                    row['values'][before]['ops_per_sec'] - 1) for row in rounds)
                       for before, after in [('baseline', 'plain'), ('baseline', 'master'), ('plain', 'master')]]
            lines.append('| ' + spec.stem + ' | ' + ' | '.join(
                [f'{rate:,.2f}' for rate in rates] + [f'{change:+.2f}%' for change in changes]) + ' |')
        (output / 'summary.md').write_text('\n'.join(lines) + '\n')
    results['complete'] = not failed
    (output / 'comparison.json').write_text(json.dumps(results, indent=2) + '\n')
    if not specs:
        raise ValueError('No workloads')
    return int(failed)
