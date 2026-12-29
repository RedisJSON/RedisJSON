"""Schema replication and promotion in the --use-slaves lane."""

from test_rdb_dictionary_replication import _replication_env, _wait_for_link, _wait_for_replica
from test_replication import _read_slave


def _full_sync(env, replica, port):
    primary = env.con
    # A partial resync would exercise command replay instead of the schema AUX record.
    primary.execute_command('DEBUG', 'CHANGE-REPL-ID')
    before = primary.info('stats')['sync_full']
    replica.execute_command('REPLICAOF', '127.0.0.1', port)
    _wait_for_link(replica)
    env.assertGreater(primary.info('stats')['sync_full'], before)
    _wait_for_replica(env, primary)


def _check_live_changes(env, replica):
    def check(command, name, expected):
        _wait_for_replica(env, env.con)
        env.assertEqual(replica.execute_command(command, name, NEVER_DECODE=True), expected)

    prefix = b'\xff\x00'
    env.expect('JSON.SCHEMA.CREATE', 'other', 'true').ok()
    check('JSON.SCHEMA.GET', 'other', b'true')
    env.expect('JSON.SCHEMA.BIND', 'other', 'PREFIX', 2, 'x:', prefix, 'POLICY', 'ALWAYS').ok()
    check('JSON.SCHEMA.BINDS', 'other', [[b'x:', b'ALWAYS'], [prefix, b'ALWAYS']])
    env.expect('JSON.SCHEMA.BIND', 'other', 'PREFIX', 1, 'x:').ok()
    check('JSON.SCHEMA.BINDS', 'other', [[b'x:', b'MODIFIED_ONLY'], [prefix, b'ALWAYS']])
    env.expect('JSON.SCHEMA.UNBIND', 'other', 'PREFIX', 1, 'x:').equal(1)
    check('JSON.SCHEMA.BINDS', 'other', [[prefix, b'ALWAYS']])
    env.expect('JSON.SCHEMA.DEL', 'other').ok()
    check('JSON.SCHEMA.GET', 'other', None)


def _check_schema_replication(diskless):
    env = _replication_env()
    primary = env.con
    replica = env.getSlaveConnection()
    port = primary.info('server')['tcp_port']
    settings = ('repl-diskless-sync', 'repl-diskless-sync-delay')
    original = {key: primary.config_get(key)[key] for key in settings}
    _wait_for_link(replica)
    try:
        primary.config_set('repl-diskless-sync', diskless)
        primary.config_set('repl-diskless-sync-delay', 0)
        replica.execute_command('REPLICAOF', 'NO', 'ONE')
        replica.execute_command('JSON.SCHEMA.CREATE', 'stale', 'true')

        # The document predates the schema and must survive loading even though it violates it.
        env.expect('JSON.SET', 'u:1', '$', '1').ok()
        env.expect('JSON.SCHEMA.CREATE', 'age', '{"minimum":18}', 'PREFIX', 1, 'u:', 'POLICY', 'ALWAYS').ok()
        env.expect('SELECT', 3).true()
        env.expect('JSON.SCHEMA.CREATE', 'age', 'false', 'PREFIX', 1, 'u:').ok()
        env.expect('SELECT', 0).true()
        _full_sync(env, replica, port)
        read = replica.execute_command
        env.assertEqual(read('JSON.SCHEMA.LIST'), ['age'])
        env.assertEqual(read('JSON.SCHEMA.GET', 'age'), '{"minimum":18}')
        env.assertEqual(read('JSON.SCHEMA.BINDS', 'age'), [['u:', 'ALWAYS']])
        env.assertEqual(read('JSON.GET', 'u:1'), '1')
        env.expect('JSON.SET', 'u:1', '$', '20').ok()
        _wait_for_replica(env, primary)
        env.assertEqual(read('JSON.GET', 'u:1'), '20')

        env.expect('SELECT', 3).true()
        replica.select(3)
        env.assertEqual(read('JSON.SCHEMA.GET', 'age'), 'false')
        env.assertEqual(read('JSON.SCHEMA.BINDS', 'age'), [['u:', 'MODIFIED_ONLY']])
        _check_live_changes(env, replica)
        env.expect('SWAPDB', 0, 3).true()
        _wait_for_replica(env, primary)
        env.assertEqual(read('JSON.SCHEMA.GET', 'age'), '{"minimum":18}')
        env.expect('FLUSHDB', 'ASYNC').true()
        _wait_for_replica(env, primary)
        env.assertEqual(read('JSON.SCHEMA.LIST'), [])
        env.expect('SELECT', 0).true()
        replica.select(0)
        env.assertEqual(read('JSON.SCHEMA.GET', 'age'), 'false')
        env.expect('FLUSHALL').true()
        _wait_for_replica(env, primary)
        env.assertEqual(read('JSON.SCHEMA.LIST'), [])

        env.expect('JSON.SCHEMA.CREATE', 'block', 'false', 'PREFIX', 1, 'u:').ok()
        _wait_for_replica(env, primary)
        read('REPLICAOF', 'NO', 'ONE')
        env.assertContains("Schema 'block'", _read_slave(replica, ['JSON.SET', 'u:1', '$', '1']))

        # No AUX record is emitted for an empty registry. Old bindings must still disappear.
        env.expect('FLUSHALL').true()
        _full_sync(env, replica, port)
        env.assertEqual(read('JSON.SCHEMA.LIST'), [])
        read('REPLICAOF', 'NO', 'ONE')
        env.assertEqual(read('JSON.SET', 'u:1', '$', '1'), 'OK')
    finally:
        primary.select(0)
        replica.select(0)
        replica.execute_command('REPLICAOF', '127.0.0.1', port)
        _wait_for_link(replica)
        for key, value in original.items():
            primary.config_set(key, value)


def test_schema_replication_with_disk_sync():
    _check_schema_replication('no')


def test_schema_replication_with_diskless_sync():
    _check_schema_replication('yes')
