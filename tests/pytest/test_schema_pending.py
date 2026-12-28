"""Target behavior for schema work that has not landed yet (MOD-22352 follow-up items).

Each test is skipped while its item is listed in SCHEMA_PENDING. Run with SCHEMA_PENDING='' to
check an item once its implementation lands, then drop it from the default list.
  F1: schema enforcement in the remaining JSON write commands
  F3: schemas survive RDB reload, restart and AOF replay
  F4: a replica that full-syncs receives the schemas
"""
import os
import redis
from common import *

PENDING = set(os.environ.get('SCHEMA_PENDING', 'F1 F3 F4').split())

SCHEMA = ('{"properties":{"age":{"type":"integer","minimum":18},"name":{"maxLength":3},'
          '"tags":{"minItems":1,"maxItems":2}},"required":["age"]}')
DOC = '{"age":18,"name":"Ann","tags":["a"]}'


def _pending(env, item):
    if item in PENDING:
        env.skip()


def _raw(env):
    params = env.getConnection().connection_pool.connection_kwargs
    return redis.Redis(host=params['host'], port=params['port'])


def _assert_enforced(env, key='user:{1}a'):
    env.expect('JSON.SET', key, '$', '{"age":1}').error().contains("Schema 'person' failed at $['age']")
    env.expect('JSON.SET', key, '$', DOC).ok()


def test_schema_pending_remaining_write_commands(env):
    _pending(env, 'F1')
    env.expect('JSON.SCHEMA.CREATE', 'person', SCHEMA, 'PREFIX', 1, 'user:').ok()
    key, other = 'user:{1}a', 'user:{1}b'
    raw = _raw(env)
    writes = [
        ('JSON.NUMINCRBY', key, '$.age', '0.5'),
        ('JSON.NUMINCRBY', key, '$.age', '-1'),
        ('JSON.NUMMULTBY', key, '$.age', '0.5'),
        ('JSON.STRAPPEND', key, '$.name', '"x"'),
        ('JSON.ARRAPPEND', key, '$.tags', '"b"', '"c"'),
        ('JSON.ARRINSERT', key, '$.tags', '0', '"b"', '"c"'),
        ('JSON.ARRPOP', key, '$.tags'),
        ('JSON.ARRTRIM', key, '$.tags', '1', '0'),
        ('JSON.MERGE', key, '$', '{"age":null}'),
        ('JSON.MERGE', key, '$', '{"age":1}'),
        ('JSON.MSET', other, '$', DOC, key, '$.age', '1'),
    ]
    for write in writes:
        env.expect('JSON.SET', key, '$', DOC).ok()
        env.cmd('DEL', other)
        before = raw.dump(key)
        env.expect(*write).error().contains("Schema 'person' failed")
        env.assertEqual(raw.dump(key), before, message=write[0])
        env.expect('EXISTS', other).equal(0)


def test_schema_pending_survives_reload_and_restart(env):
    _pending(env, 'F3')
    env.expect('JSON.SCHEMA.CREATE', 'person', SCHEMA, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'person', 'PREFIX', 1, 'admin:', 'POLICY', 'ALWAYS').ok()
    env.expect('SELECT', 1).true()
    env.expect('JSON.SCHEMA.CREATE', 'other_db', 'true').ok()
    env.expect('SELECT', 0).true()
    for reload in (env.dumpAndReload, env.restartAndReload):
        reload()
        env.expect('JSON.SCHEMA.GET', 'person').equal(SCHEMA)
        env.assertEqual(sorted(env.cmd('JSON.SCHEMA.BINDS', 'person')),
                        [['admin:', 'ALWAYS'], ['user:', 'MODIFIED_ONLY']])
        _assert_enforced(env)
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.LIST').equal(['other_db'])
        env.expect('SELECT', 0).true()


def test_schema_pending_full_sync_carries_schemas(env):
    _pending(env, 'F4')
    if not env.useSlaves:
        env.skip()
    env.expect('JSON.SCHEMA.CREATE', 'person', SCHEMA, 'PREFIX', 1, 'user:').ok()
    replica = env.getSlaveConnection()
    info = replica.info('replication')
    host, port = info['master_host'], info['master_port']
    # Make the replica's history diverge so that reconnecting needs a full sync.
    replica.execute_command('REPLICAOF', 'NO', 'ONE')
    replica.execute_command('SET', 'diverge', 1)
    replica.execute_command('REPLICAOF', host, port)
    with TimeLimit(30):
        while replica.info('replication').get('master_link_status') != 'up':
            pass
    env.expect('WAIT', 1, 10000).equal(1)
    env.assertEqual(replica.execute_command('JSON.SCHEMA.GET', 'person'), SCHEMA)
