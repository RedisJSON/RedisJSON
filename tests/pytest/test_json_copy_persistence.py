import json
import shlex
from pathlib import Path

from RLTest import Env
from test_json_copy import expect_copy, copy_response, copy_rows
from test_auto_create_paths import _turn_aof_on, _turn_aof_off, _wait_aof_rewrite
from test_replication import _wait_link_up


def _assert_documents(env, connection, expected, deadline, destination):
    for key, value in expected.items():
        raw = connection.execute_command('JSON.GET', key)
        env.assertEqual(None if raw is None else json.loads(raw), value,
                        message=f'{key}: persisted document differs')
    env.assertEqual(connection.execute_command('PEXPIRETIME', destination), deadline)


def _exercise_copy(env, prefix, verify):
    """Six successful copy commands; conditions, an error and a self-copy must not write."""
    source, destination, created = [prefix + suffix for suffix in (':src', ':dst', ':new')]
    value = {'city': 'Haifa', 'streets': [1, 2]}
    env.expect('JSON.SET', source, '$', json.dumps({'value': value})).ok()
    env.cmd('PEXPIRE', source, 600000)
    env.expect('JSON.SET', destination, '$', '{"keep":1,"target":{}}').ok()
    env.cmd('PEXPIRE', destination, 600000)
    deadline = env.cmd('PEXPIRETIME', destination)
    expected = {source: {'value': value}, destination: {'keep': 1, 'target': value}}

    expect_copy(env, source, '$.value', destination, '$.target', 'XX')
    verify(expected, deadline, destination)
    expect_copy(env, source, '$.value', created, '$', 'NX')
    expected[created] = value
    env.expect('PTTL', created).equal(-1)
    verify(expected, deadline, destination)

    rows = copy_rows(env, env.cmd('JSON.COPY', source, '$.value', created, '$.*'))
    env.assertEqual({path for path, _ in rows}, {"$['city']", "$['streets']"})
    env.assertTrue(all(json.loads(serialized) == value for _, serialized in rows))
    expected[created] = {'city': value, 'streets': value}
    verify(expected, deadline, destination)

    env.expect('JSON.COPY', source, '$.value', destination, '$.target', 'NX').equal(copy_response(env, []))
    env.expect('JSON.COPY', source, '$.value', destination, '$.missing', 'XX').equal(copy_response(env, []))
    env.expect('JSON.COPY', source, '$.missing', destination, '$.target').raiseError().contains('source path')
    verify(expected, deadline, destination)

    expect_copy(env, destination, '$.target', destination, '$.target.backup')
    expected[destination] = {'keep': 1, 'target': dict(value, backup=value)}
    verify(expected, deadline, destination)
    expect_copy(env, destination, '$.target.backup', destination, '$.target')
    expected[destination] = {'keep': 1, 'target': value}
    verify(expected, deadline, destination)
    expect_copy(env, destination, '$.target', destination, '$')
    expected[destination] = value
    env.expect('JSON.COPY', destination, '$', destination, '$', 'XX').equal(copy_response(env, []))
    verify(expected, deadline, destination)

    # Replay must use the source at copy time, not its later state or existence.
    env.expect('JSON.SET', source, '$.value.city', '"Paris"').ok()
    env.cmd('DEL', source)
    expected[source] = None
    verify(expected, deadline, destination)
    return expected, deadline, destination, created


def test_json_copy_replication(env):
    env.skipOnCluster()
    # Match the existing replication suite: RLTest can hang stopping an AOF replica.
    env.skipOnAOF()
    env = Env(useSlaves=True, protocol=2, decodeResponses=True)
    primary, replica = env.getConnection(), env.getSlaveConnection()
    _wait_link_up(env)

    def verify(expected, deadline, destination):
        _assert_documents(env, primary, expected, deadline, destination)
        env.assertEqual(primary.execute_command('WAIT', 1, 5000), 1)
        _assert_documents(env, replica, expected, deadline, destination)

    _, _, _, created = _exercise_copy(env, '{copy-replication}', verify)
    env.assertEqual(replica.execute_command('PTTL', created), -1)


def test_json_copy_aof_replay_and_rewrite(env):
    env.skipOnCluster()
    env = Env(protocol=2, decodeResponses=True)
    enabled_here = not env.useAof
    old_dir = _turn_aof_on(env) if enabled_here else None
    try:
        _wait_aof_rewrite(env)
        # Freeze rewrites while checking the actual incremental command stream.
        old_rewrite = env.cmd('CONFIG', 'GET', 'auto-aof-rewrite-percentage')[1]
        env.cmd('CONFIG', 'SET', 'auto-aof-rewrite-percentage', 0)
        try:
            def verify(expected, deadline, destination):
                _assert_documents(env, env.getConnection(), expected, deadline, destination)

            before = _exercise_copy(env, '{copy-aof-before}', verify)
            # DEBUG LOADAOF flushes and reloads from persistence, not the live keys.
            env.cmd('DEBUG', 'LOADAOF')
            verify(*before[:3])
            env.expect('PTTL', before[3]).equal(-1)

            env.cmd('BGREWRITEAOF')
            _wait_aof_rewrite(env)
            after = _exercise_copy(env, '{copy-aof-after}', verify)
            env.cmd('DEBUG', 'LOADAOF')
            verify(*before[:3])
            verify(*after[:3])
            env.expect('PTTL', after[3]).equal(-1)

            # The rewrite puts the first batch in the RDB preamble. Only the six
            # successful copies in the second batch belong in the incremental AOF.
            # CI workers share dir, but each server has its own AOF manifest.
            aof_dir = (Path(env.cmd('CONFIG', 'GET', 'dir')[1]) /
                       env.cmd('CONFIG', 'GET', 'appenddirname')[1])
            manifest = aof_dir / (env.cmd('CONFIG', 'GET', 'appendfilename')[1] + '.manifest')
            incremental = []
            for line in manifest.read_text().splitlines():
                tokens = shlex.split(line)
                fields = dict(zip(tokens[::2], tokens[1::2]))
                if fields.get('type') == 'i':
                    incremental.append(aof_dir / fields['file'])
            env.assertTrue(bool(incremental), message='incremental AOF not found')
            copies = sum(path.read_bytes().upper().count(b'JSON.COPY') for path in incremental)
            env.assertEqual(copies, 6, message='missing, duplicate or skipped copies propagated')
        finally:
            env.cmd('CONFIG', 'SET', 'auto-aof-rewrite-percentage', old_rewrite)
    finally:
        if enabled_here:
            _turn_aof_off(env, old_dir)
