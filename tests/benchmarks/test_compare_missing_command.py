"""A missing baseline command skips comparison, not candidate validation."""
import json
from pathlib import Path
import tempfile
import unittest

from benchmark_jobs import merge_results
from compare_local import check_unknown_command, run_pairs, summary


class MissingCommandTests(unittest.TestCase):
    def run_comparison(self, missing=(), broken=()):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            output = root / 'shard-0'
            output.mkdir()
            modules = {'baseline': 'old', 'pr': 'new'}
            results = {'modules': modules, 'redis': 'Redis test', 'benchmarks': {}}
            calls = []

            def run(spec, module, directory):
                calls.append(directory.name)
                directory.mkdir(parents=True)
                log = "ERR unknown command 'JSON.COUNT'" if directory.name in missing else 'OK'
                (directory / 'runner.log').write_text(log)
                check_unknown_command(directory)
                if directory.name in broken:
                    raise RuntimeError('Connection failed')
                return {'ops_per_sec': 100}

            status = run_pairs([Path('new.yml')], modules, output, run, results)
            plan = {'modules': modules, 'redis': 'Redis test', 'shards': [['new.yml']]}
            merged, failed = merge_results(plan, root)
            return status, failed, calls, summary(merged)

    def test_missing_baseline_skips_without_retries_and_merges(self):
        status, failed, calls, report = self.run_comparison(missing=['baseline'])
        self.assertEqual(status, 0)
        self.assertFalse(failed)
        self.assertEqual(calls, ['baseline', 'pr'])
        self.assertIn('<strong>SKIP</strong>', report)

    def test_missing_candidate_still_fails(self):
        for missing in [['pr'], ['baseline', 'pr']]:
            with self.subTest(missing=missing):
                status, failed, _, report = self.run_comparison(missing=missing)
                self.assertEqual(status, 1)
                self.assertTrue(failed)
                self.assertIn('<strong>ERROR</strong>', report)

    def test_other_errors_still_fail(self):
        for missing, broken in [([], ['baseline']), (['baseline'], ['pr'])]:
            with self.subTest(missing=missing, broken=broken):
                status, failed, _, _ = self.run_comparison(missing, broken)
                self.assertEqual(status, 1)
                self.assertTrue(failed)

    def test_supported_commands_are_compared(self):
        status, failed, _, report = self.run_comparison()
        self.assertEqual(status, 0)
        self.assertFalse(failed)
        self.assertNotIn('<strong>SKIP</strong>', report)
        self.assertIn('+0.00%', report)


if __name__ == '__main__':
    unittest.main()
