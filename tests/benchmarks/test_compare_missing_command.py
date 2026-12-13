"""A missing baseline command skips comparison, not candidate validation."""
import json
from pathlib import Path
import tempfile
import unittest

from benchmark_jobs import merge_results
from compare_local import UnknownCommandError, check_commands, run_pairs, summary


class MissingCommandTests(unittest.TestCase):
    def test_command_info_for_both_benchmark_tools(self):
        configs = [
            {"clientconfig": [{"tool": "redis-benchmark"},
                              {"parameters": [{"command": "JSON.COUNT doc '$.*'"}]}]},
            {"clientconfig": {"tool": "memtier_benchmark",
                              "arguments": "--command 'JSON.COUNT doc $' --command='GET key'"}},
        ]
        for config, expected in zip(configs, [["JSON.COUNT"], ["JSON.COUNT", "GET"]]):
            with self.subTest(config=config):
                def command_info(names):
                    self.assertEqual(names, expected)
                    return [None] + [[name] for name in names[1:]]
                with self.assertRaises(UnknownCommandError):
                    check_commands(config, command_info)
                with self.assertRaises(ValueError):
                    check_commands(config, lambda names: "NOPERM")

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
                config = {"clientconfig": {"tool": "memtier_benchmark",
                                           "arguments": "--command 'JSON.COUNT doc $'"}}
                check_commands(config, lambda names: [None] if directory.name in missing else [["json.count"]])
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
