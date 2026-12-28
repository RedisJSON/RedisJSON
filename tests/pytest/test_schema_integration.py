import time
import redis
from redis.exceptions import ResponseError
from RLTest import Env
from common import *

ADULT = '{"properties":{"age":{"minimum":18}}}'
MANAGEMENT_WRITES = ['json.schema.create', 'json.schema.bind', 'json.schema.unbind', 'json.schema.del']
MANAGEMENT_READS = ['json.schema.get', 'json.schema.list', 'json.schema.binds']


def _client(env, **kwargs):
    params = env.getConnection().connection_pool.connection_kwargs
    return redis.Redis(host=params['host'], port=params['port'], **kwargs)


def test_schema_rejections_inside_multi_exec(env):
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:').ok()
    pipe = env.getConnection().pipeline(transaction=True)
    pipe.execute_command('JSON.SET', 'user:{1}a', '$', '{"age":30}')
    pipe.execute_command('JSON.SET', 'user:{1}a', '$.age', '1')
    pipe.execute_command('JSON.SET', 'user:{1}b', '$', '{"age":1}')
    pipe.execute_command('INCR', 'user:{1}counter')
    replies = pipe.execute(raise_on_error=False)
    env.assertEqual(replies[0], 'OK')
    for reply in replies[1:3]:
        env.assertTrue(isinstance(reply, ResponseError) and "Schema 'adult' failed" in str(reply), message=reply)
    env.assertEqual(replies[3], 1)
    env.expect('JSON.GET', 'user:{1}a').equal('{"age":30}')
    env.expect('EXISTS', 'user:{1}b').equal(0)


def test_schema_rejections_reach_scripts(env):
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:').ok()
    call = "return redis.call('JSON.SET', KEYS[1], '$', ARGV[1])"
    pcall = "return redis.pcall('JSON.SET', KEYS[1], '$', ARGV[1])['err']"
    env.expect('EVAL', call, 1, 'user:1', '{"age":1}').error().contains("Schema 'adult' failed at $['age']")
    env.expect('EVAL', pcall, 1, 'user:1', '{"age":1}').contains("Schema 'adult' failed at $['age']")
    env.expect('EXISTS', 'user:1').equal(0)
    env.expect('EVAL', call, 1, 'user:1', '{"age":18}').ok()
    env.expect('EVAL_RO', "return redis.call('JSON.SCHEMA.GET', 'adult')", 0).equal(ADULT)
    env.expect('EVAL_RO', "return #redis.call('JSON.SCHEMA.VALIDATE', KEYS[1])", 1, 'user:1').equal(0)
    env.expect('EVAL_RO', "return redis.call('JSON.SCHEMA.CREATE', 'x', 'true')", 0).error().contains(
        'Write commands are not allowed from read-only scripts')


def test_schema_rejected_writes_emit_no_keyspace_events(env):
    schema = '{"properties":{"age":{"minimum":18},"ok":{"const":true},"list":{"minItems":1}},"required":["age"]}'
    env.expect('JSON.SET', 'user:{1}', '$', '{"age":30,"ok":true,"list":[1]}').ok()
    env.expect('JSON.SET', 'src:{1}', '$', '1').ok()
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('CONFIG', 'SET', 'notify-keyspace-events', 'KEA').ok()
    pubsub = env.getConnection().pubsub()
    pubsub.psubscribe('__keyevent@0__:*')
    pubsub.get_message(timeout=1)

    for args in [('JSON.SET', 'user:{1}', '$.age', '1'), ('JSON.TOGGLE', 'user:{1}', '$.ok'),
                 ('JSON.DEL', 'user:{1}', '$.age'), ('JSON.FORGET', 'user:{1}', '$.age'),
                 ('JSON.CLEAR', 'user:{1}', '$.list'), ('JSON.COPY', 'src:{1}', '$', 'user:{1}', '$.age')]:
        env.expect(*args).error().contains("Schema 'adult' failed")
    env.expect('JSON.SET', 'user:{1}', '$.age', '31').ok()

    events, deadline = [], time.time() + 1
    while time.time() < deadline:
        message = pubsub.get_message(timeout=0.1)
        if message and message['type'] == 'pmessage':
            events.append((message['channel'].split(':', 1)[1], message['data']))
    env.assertEqual(events, [('json.set', 'user:{1}')])
    pubsub.close()


def test_schema_command_replies_resp3():
    env = Env(protocol=3)
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'admin:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.GET', 'adult').equal(ADULT)
    env.expect('JSON.SCHEMA.GET', 'missing').equal(None)
    env.expect('JSON.SCHEMA.LIST').equal(['adult'])
    env.assertEqual(sorted(env.cmd('JSON.SCHEMA.BINDS', 'adult')), [['admin:', 'ALWAYS'], ['user:', 'MODIFIED_ONLY']])
    env.expect('JSON.SCHEMA.UNBIND', 'adult', 'PREFIX', 2, 'admin:', 'none:').equal(1)
    env.expect('JSON.SET', 'user:1', '$', '{"age":20}').ok()
    env.expect('JSON.SCHEMA.VALIDATE', 'user:1').equal([])
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'user:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SET', 'user:1', '$.age', '1').error().contains("Schema 'adult' failed at $['age']")


def test_schema_command_metadata(env):
    info = env.cmd('COMMAND', 'INFO', *MANAGEMENT_WRITES, *MANAGEMENT_READS, 'json.schema.validate')
    for name in MANAGEMENT_WRITES:
        command = info[name]
        env.assertContains('write', command['flags'], message=name)
        env.assertEqual(command['tips'], ['request_policy:all_shards', 'response_policy:all_succeeded'], message=name)
        env.assertEqual(command['key_specifications'], [], message=name)
    # Registering may grow memory; removing must stay possible when the server is out of memory.
    env.assertContains('denyoom', info['json.schema.create']['flags'])
    env.assertContains('denyoom', info['json.schema.bind']['flags'])
    env.assertNotContains('denyoom', info['json.schema.unbind']['flags'])
    env.assertNotContains('denyoom', info['json.schema.del']['flags'])
    for name in MANAGEMENT_READS + ['json.schema.validate']:
        env.assertContains('readonly', info[name]['flags'], message=name)
        env.assertEqual(info[name]['tips'], [], message=name)
    conn = env.getConnection()
    env.assertEqual(conn.command_getkeys('JSON.SCHEMA.VALIDATE', 'user:1'), ['user:1'])
    try:
        conn.command_getkeys('JSON.SCHEMA.CREATE', 'adult', 'true', 'PREFIX', 1, 'user:')
        env.assertTrue(False, message='JSON.SCHEMA.CREATE reported key arguments')
    except ResponseError as e:
        env.assertContains('no key arguments', str(e))


def test_schema_management_under_maxmemory(env):
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 2, 'user:', 'admin:').ok()
    env.expect('JSON.SET', 'user:1', '$', '{"age":20}').ok()
    env.expect('CONFIG', 'SET', 'maxmemory', 1).ok()
    try:
        env.expect('JSON.SCHEMA.CREATE', 'other', 'true').error().contains('maxmemory')
        env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'vip:').error().contains('maxmemory')
        env.expect('JSON.SCHEMA.GET', 'adult').equal(ADULT)
        env.expect('JSON.SCHEMA.VALIDATE', 'user:1').equal([])
        env.expect('JSON.SCHEMA.UNBIND', 'adult', 'PREFIX', 1, 'admin:').equal(1)
        env.expect('JSON.SCHEMA.DEL', 'adult').ok()
        env.expect('JSON.SCHEMA.LIST').equal([])
    finally:
        env.cmd('CONFIG', 'SET', 'maxmemory', 0)


def test_schema_replica_rejects_management_writes(env):
    if not env.useSlaves:
        env.skip()
    # Finish the initial full sync first: its RDB carries no schemas yet (pending F4).
    env.expect('WAIT', 1, 10000).equal(1)
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:').ok()
    env.expect('WAIT', 1, 10000).equal(1)
    replica = env.getSlaveConnection()
    for args in [('JSON.SCHEMA.CREATE', 'x', 'true'), ('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'vip:'),
                 ('JSON.SCHEMA.UNBIND', 'adult', 'PREFIX', 1, 'user:'), ('JSON.SCHEMA.DEL', 'adult')]:
        try:
            replica.execute_command(*args)
            env.assertTrue(False, message=f'{args[0]} ran on a read-only replica')
        except ResponseError as e:
            env.assertContains('read only replica', str(e))
    env.assertEqual(replica.execute_command('JSON.SCHEMA.LIST'), ['adult'])
    env.assertEqual(replica.execute_command('JSON.SCHEMA.BINDS', 'adult'), [['user:', 'MODIFIED_ONLY']])


def test_schema_acl_dangerous_category_gates_management(env):
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:').ok()
    env.expect('ACL', 'SETUSER', 'app', 'on', '>pw', '~*', '+@json', '+@connection', '-@dangerous').ok()
    app = _client(env, username='app', password='pw', decode_responses=True)
    env.assertEqual(app.execute_command('JSON.SET', 'user:1', '$', '{"age":20}'), 'OK')
    try:
        app.execute_command('JSON.SET', 'user:1', '$.age', '1')
        env.assertTrue(False, message='an invalid write passed for a user without @dangerous')
    except ResponseError as e:
        env.assertContains("Schema 'adult' failed", str(e))
    env.assertEqual(app.execute_command('JSON.SCHEMA.GET', 'adult'), ADULT)
    env.assertEqual(app.execute_command('JSON.SCHEMA.LIST'), ['adult'])
    env.assertEqual(app.execute_command('JSON.SCHEMA.BINDS', 'adult'), [['user:', 'MODIFIED_ONLY']])
    env.assertEqual(app.execute_command('JSON.SCHEMA.VALIDATE', 'user:1'), [])
    for args in [('JSON.SCHEMA.CREATE', 'x', 'true'), ('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'vip:'),
                 ('JSON.SCHEMA.UNBIND', 'adult', 'PREFIX', 1, 'user:'), ('JSON.SCHEMA.DEL', 'adult')]:
        try:
            app.execute_command(*args)
            env.assertTrue(False, message=f'{args[0]} ran without @dangerous')
        except ResponseError as e:
            env.assertContains('no permissions', str(e))
    env.expect('JSON.SCHEMA.BINDS', 'adult').equal([['user:', 'MODIFIED_ONLY']])


def _assert_lands_unvalidated(env, key, doc):
    env.expect('JSON.GET', key).equal(doc)
    violations = env.cmd('JSON.SCHEMA.VALIDATE', key)
    env.assertEqual([v[0] for v in violations], ['adult'], message=key)


def test_schema_core_key_commands_skip_validation(env):
    # RENAME, COPY and RESTORE are core commands, not validated JSON writes: an invalid document
    # lands in a bound prefix as is, even over a valid one, and only VALIDATE reports it.
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:').ok()
    bad = '{"age":1}'
    env.expect('JSON.SET', 'src:{a}', '$', bad).ok()
    env.expect('JSON.SET', 'user:{a}2', '$', '{"age":30}').ok()

    env.expect('COPY', 'src:{a}', 'user:{a}1').equal(1)
    env.expect('COPY', 'src:{a}', 'user:{a}2', 'REPLACE').equal(1)
    dump = _client(env).execute_command('DUMP', 'src:{a}')
    env.expect('RESTORE', 'user:{a}3', 0, dump).ok()
    env.expect('RENAMENX', 'src:{a}', 'user:{a}4').equal(1)
    env.expect('JSON.SET', 'src:{a}', '$', bad).ok()
    env.expect('RENAME', 'src:{a}', 'user:{a}5').true()
    for n in range(1, 6):
        _assert_lands_unvalidated(env, f'user:{{a}}{n}', bad)


def test_schema_move_from_another_database_skips_validation(env):
    # Schemas belong to one database: db 1 has none, so the write there passes, and MOVE
    # brings the invalid document into db 0 unchecked.
    env.skipOnCluster()
    env.expect('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:').ok()
    db1 = _client(env, db=1, decode_responses=True)
    env.assertEqual(db1.execute_command('JSON.SCHEMA.LIST'), [])
    env.assertEqual(db1.execute_command('JSON.SET', 'user:1', '$', '{"age":1}'), 'OK')
    env.assertEqual(db1.execute_command('MOVE', 'user:1', 0), 1)
    _assert_lands_unvalidated(env, 'user:1', '{"age":1}')
