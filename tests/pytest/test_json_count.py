import json
import time
import redis
from RLTest import Env

DOC = {
    'a': 1, 'null': None, 'false': False, 'zero': 0, 'empty_str': '', 'str': 'text',
    'arr': [1, 2, 3], 'empty_arr': [], 'empty_obj': {},
    'obj': {'x': {'y': None}, 'k': [{'v': 1}, {'v': None}]},
    'nested': [[], [None], {'deep': {'deeper': 'x'}}],
    'a.b': 1, "it's": 2, '': 3, 'שלום': 4, '$d': 5,
}

# (path, expected). Plain `$.name` / `$[index]` / `$['name']` paths take the static
# scanner; wildcards, slices, unions, filters, `..` and escaped names take pest.
PATHS = [
    # static
    ('$', 1), ('$.a', 1), ('$.null', 1), ('$.false', 1), ('$.zero', 1), ('$.empty_str', 1),
    ('$.empty_arr', 1), ('$.empty_obj', 1), ('$.missing', 0),
    ('$.a.b', 0), ('$.str.x', 0), ('$.null.x', 0), ('$.str[0]', 0),
    ('$.arr[0]', 1), ('$.arr[3]', 0), ('$.arr[-1]', 1), ('$.empty_arr[0]', 0), ('$.empty_arr[-1]', 0),
    # A negative index past the start selects element 0, as in JSON.GET.
    ('$.arr[-100]', 1),
    ("$['a.b']", 1), ("$['']", 1), ("$['שלום']", 1), ('$.$d', 1),
    ('$.obj.x.y', 1), ('$.nested[1][0]', 1), ('$.nested[2].deep.deeper', 1),
    # pest
    ('$.arr[*]', 3), ('$.empty_arr[*]', 0), ('$.empty_obj.*', 0), ('$.a[*]', 0), ('$.str[*]', 0),
    ('$.arr[0:0]', 0), ('$.arr[5:9]', 0), ('$.arr[1:]', 2), ('$.arr[::2]', 2),
    ("$['a','missing']", 1), ("$['missing','a']", 1), ("$['missing','missing2']", 0),
    ('$.arr[0,99]', 1), ('$.arr[99,100]', 0),
    ('$.obj.k[?(@.v == null)]', 1), ('$.obj.k[?(@.v == 2)]', 0), ('$.obj.k[?(@.v)]', 2), ('$.obj.k[?(@.w)]', 0),
    ('$.arr[?(@ > 2)]', 1), ('$.arr[?(@ > 3)]', 0), ('$.obj.k[?count(@.*) == 1]', 2),
    ("$.obj.k[?match(@.v, '1')]", 0),
    ('$..y', 1), ('$..deeper', 1), ('$..nothing', 0), ('$..*', 32), ('$.empty_obj..*', 0),
    ('$.nested[0][*]', 0), ('$.nested[*].deep', 1), ('$.*', 16), ('$[*]', 16),
    ('$["it\'s"]', 1),
]


def test_json_count_matches():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        env.expect('JSON.SET', 'doc', '$', json.dumps(
            {'items': [None, False, 0, '', [], {}], 'nested': {'x': 1}})).ok()
        for path, expected in [('$', 1), ('$.items[*]', 6), ('$.items[0,0]', 2), ('.items', 1), ('$..x', 1)]:
            env.expect('JSON.COUNT', 'doc', path).equal(expected)
        for index in range(6):
            env.expect('JSON.COUNT', 'doc', '$.items[%d]' % index).equal(1)
        for path in ['$.absent', '$.items[99]', '$.items[?(@ == 42)]', '$..missing']:
            env.expect('JSON.COUNT', 'doc', path).equal(0)
        env.expect('JSON.COUNT', 'missing', '$').equal(0)
        env.expect('EXISTS', 'missing').equal(0)


def test_json_count_agrees_with_json_get():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        env.expect('JSON.SET', 'doc', '$', json.dumps(DOC)).ok()
        for path, expected in PATHS:
            matches = json.loads(env.cmd('JSON.GET', 'doc', path))
            env.assertEqual(len(matches), expected, message='JSON.GET ' + path)
            env.assertEqual(env.cmd('JSON.COUNT', 'doc', path), expected, message='JSON.COUNT ' + path)


def test_json_count_legacy_paths():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', json.dumps(DOC)).ok()
    for path in ['.', 'a', '.a', '.null', '.obj.x.y', 'obj.x', '..y', '.arr[-1]', '["a"]']:
        env.expect('JSON.COUNT', 'doc', path).equal(1)
    # A legacy path counts every match, though legacy JSON.GET returns only the first one.
    for path, expected, first in [('.arr[*]', 3, 1), ('..v', 2, 1), ('.obj.k[*]', 2, {'v': 1}), ('.*', 16, 1)]:
        env.expect('JSON.COUNT', 'doc', path).equal(expected)
        env.assertEqual(json.loads(env.cmd('JSON.GET', 'doc', path)), first, message=path)
    env.expect('JSON.COUNT', 'missing', '.a').equal(0)
    # Legacy JSON.GET fails on these paths; JSON.COUNT answers 0.
    for path in ['.missing', 'missing', '.a.b', '.arr[99]', '.obj.x.nope', '.empty_arr[*]']:
        env.expect('JSON.COUNT', 'doc', path).equal(0)
        env.expect('JSON.GET', 'doc', path).raiseError().contains('does not exist')


# Paths that select the same value more than once, directly or through overlapping `..`.
REPEATED_PATHS = [
    ('$.arr[0,0]', 2), ('$.arr[-1,2]', 2), ("$['a','a']", 2), ("$['obj','obj']", 2),
    ('$..k..v', 2), ('$.obj..*', 7), ('$..*..*', 27),
]

# Commands that answer once per match, with their arguments after the path.
PER_MATCH_COMMANDS = [
    ('JSON.TYPE',), ('JSON.STRLEN',), ('JSON.ARRLEN',), ('JSON.OBJLEN',), ('JSON.OBJKEYS',),
    ('JSON.ARRINDEX', '1'), ('JSON.DEBUG', 'MEMORY'),
    ('JSON.NUMINCRBY', '1'), ('JSON.NUMMULTBY', '2'), ('JSON.TOGGLE',), ('JSON.STRAPPEND', '"z"'),
    ('JSON.ARRAPPEND', '0'), ('JSON.ARRINSERT', '0', '0'), ('JSON.ARRPOP',), ('JSON.ARRTRIM', '0', '0'),
]


def test_json_count_matches_per_match_replies():
    # Each per-match command replies once per selection, repeated selections included,
    # so its reply has JSON.COUNT entries. Writes run on a fresh copy of the document.
    env = Env(decodeResponses=True)
    for path, expected in [p for p in PATHS if p[0].startswith('$')] + REPEATED_PATHS:
        env.expect('JSON.SET', 'doc', '$', json.dumps(DOC)).ok()
        env.expect('JSON.COUNT', 'doc', path).equal(expected)
        env.assertEqual(len(json.loads(env.cmd('JSON.GET', 'doc', path))), expected, message='JSON.GET ' + path)
        env.assertEqual(len(json.loads(env.cmd('JSON.PATH', 'doc', path))), expected, message='JSON.PATH ' + path)
        for command in PER_MATCH_COMMANDS:
            env.expect('JSON.SET', 'doc', '$', json.dumps(DOC)).ok()
            name, args = command[0], command[1:]
            if name == 'JSON.DEBUG':
                reply = env.cmd(name, args[0], 'doc', path)
            else:
                reply = env.cmd(name, 'doc', path, *args)
            if isinstance(reply, str):
                reply = json.loads(reply)  # NUMINCRBY and NUMMULTBY reply with a JSON array
            env.assertEqual(len(reply), expected, message='%s %s' % (name, path))


def test_json_count_counts_selections_not_values():
    # JSON.COUNT counts a value once per selection. JSON.DEL and JSON.CLEAR change each
    # selected value once and count it once.
    env = Env(decodeResponses=True)
    # `arr` mixes types on purpose: JSON.CLEAR currently errors on an element of an all-number array.
    doc = {'n': 1, 's': 'x', 'arr': [1, 'x'], 'o': {'n': 2}}
    for path, count, changed, after_del, after_clear in [
        ("$['n','n']", 2, 1,
         {'s': 'x', 'arr': [1, 'x'], 'o': {'n': 2}}, {'n': 0, 's': 'x', 'arr': [1, 'x'], 'o': {'n': 2}}),
        ('$.arr[0,0]', 2, 1,
         {'n': 1, 's': 'x', 'arr': ['x'], 'o': {'n': 2}}, {'n': 1, 's': 'x', 'arr': [0, 'x'], 'o': {'n': 2}}),
        ("$['o','o']", 2, 1,
         {'n': 1, 's': 'x', 'arr': [1, 'x']}, {'n': 1, 's': 'x', 'arr': [1, 'x'], 'o': {}}),
        # Without repeated selections all three agree.
        ('$..n', 2, 2,
         {'s': 'x', 'arr': [1, 'x'], 'o': {}}, {'n': 0, 's': 'x', 'arr': [1, 'x'], 'o': {'n': 0}}),
    ]:
        for command, after in [('JSON.DEL', after_del), ('JSON.CLEAR', after_clear)]:
            env.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()
            env.expect('JSON.COUNT', 'doc', path).equal(count)
            env.expect(command, 'doc', path).equal(changed)
            env.assertEqual(json.loads(env.cmd('JSON.GET', 'doc', '$')), [after], message='%s %s' % (command, path))


def test_json_count_replies_integer_on_resp3():
    env = Env(protocol=3, decodeResponses=True)
    # This client decodes a RESP3 boolean as bool, so the type check below can fail.
    env.assertTrue(env.cmd('EVAL', 'redis.setresp(3); return true', 0) is True)
    env.expect('JSON.SET', 'doc', '$', '{"a":null,"b":1}').ok()
    for key, path, expected in [('doc', '$.a', 1), ('doc', '$.*', 2), ('doc', '$.missing', 0), ('missing', '$', 0)]:
        reply = env.cmd('JSON.COUNT', key, path)
        env.assertEqual(type(reply), int, message=path)
        env.assertEqual(reply, expected, message=path)


def test_json_count_errors():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"a":1,"arr":[1],"obj":{"x":1}}').ok()
    for key in ['doc', 'missing']:
        for path in ['$[', '', '$.', '$..', '$.a[', '$[?(@.a ==)]', '$.arr[1.5]']:
            env.expect('JSON.COUNT', key, path).raiseError()
        for path in ['$.a + 1', '-$.a', '$.arr.length()', '$.obj.keys()', '$.obj~', '$.arr.append(2)']:
            env.expect('JSON.COUNT', key, path).raiseError().contains('projection')
        env.expect('JSON.COUNT', key, b'$.\xff').raiseError().contains('UTF-8')
    env.cmd('SET', 'string', 'value')
    env.cmd('HSET', 'hash', 'f', 'v')
    env.cmd('RPUSH', 'list', 'v')
    env.cmd('SADD', 'set', 'v')
    env.cmd('ZADD', 'zset', 1, 'v')
    env.cmd('XADD', 'stream', '*', 'f', 'v')
    for key in ['string', 'hash', 'list', 'set', 'zset', 'stream']:
        env.expect('JSON.COUNT', key, '$').raiseError().contains('wrong Redis type')
    # Unsupported options are rejected, not ignored.
    for args in [(), ('doc',), ('doc', '$', '$'), ('doc', '$', 'COUNT'), ('doc', '$', 'FORMAT', 'STRING')]:
        env.expect('JSON.COUNT', *args).raiseError().contains('wrong number of arguments')


def test_json_count_is_read_only():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    env.expect('PEXPIRE', 'doc', 100000).equal(1)
    expire_at = env.cmd('PEXPIRETIME', 'doc')
    for key in ['doc', 'missing']:
        for path in ['$', '$.a', '$.missing', '.missing']:
            env.cmd('JSON.COUNT', key, path)
        for path in ['$.a + 1', '$[']:
            env.expect('JSON.COUNT', key, path).raiseError()
    env.expect('JSON.GET', 'doc', '$').equal('[{"a":1}]')
    env.expect('PEXPIRETIME', 'doc').equal(expire_at)
    env.expect('EXISTS', 'missing').equal(0)

    env.expect('JSON.SET', 'short', '$', '{"a":1}').ok()
    env.expect('PEXPIRE', 'short', 1).equal(1)
    time.sleep(0.01)
    env.expect('JSON.COUNT', 'short', '$').equal(0)


def test_json_count_getkeys():
    env = Env(decodeResponses=True)
    env.expect('COMMAND GETKEYS', 'JSON.COUNT', 'doc', '$').equal(['doc'])


def test_json_count_command_info():
    env = Env(decodeResponses=True)
    info = env.cmd('COMMAND', 'INFO', 'json.count')['json.count']
    env.assertEqual(info['arity'], 3)
    env.assertEqual((info['first_key_pos'], info['last_key_pos'], info['step_count']), (1, 1, 1))
    env.assertContains('readonly', info['flags'])
    for flag in ['write', 'denyoom', 'noscript']:
        env.assertNotContains(flag, info['flags'])


COUNT_LIB = """#!lua name=json_count_test
redis.register_function{function_name='count_ro', flags={'no-writes'},
    callback=function(keys, args) return redis.call('JSON.COUNT', keys[1], args[1]) end}
"""
COUNT_SCRIPT = "return redis.call('JSON.COUNT', KEYS[1], ARGV[1])"


def _count_from_every_caller(con, key, path):
    with con.pipeline(transaction=True) as pipe:
        pipe.execute_command('JSON.COUNT', key, path)
        in_multi = pipe.execute()[0]
    return [con.execute_command('JSON.COUNT', key, path), in_multi,
            con.execute_command('EVAL', COUNT_SCRIPT, 1, key, path),
            con.execute_command('EVAL_RO', COUNT_SCRIPT, 1, key, path),
            con.execute_command('FCALL_RO', 'count_ro', 1, key, path)]


def test_json_count_in_transactions_scripts_and_oom():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    con.execute_command('JSON.SET', 'doc', '$', '{"a":null,"c":1}')
    con.execute_command('FUNCTION', 'LOAD', 'REPLACE', COUNT_LIB)
    cases = [('doc', '$.*', 2), ('doc', '$.a', 1), ('doc', '$.b', 0), ('missing', '$', 0)]
    try:
        # JSON.COUNT is not deny-oom, so it keeps answering while writes are refused.
        for maxmemory in (0, 1):
            con.execute_command('CONFIG', 'SET', 'maxmemory', maxmemory)
            if maxmemory:
                env.expect('JSON.SET', 'doc', '$.b', '1').error().contains('maxmemory')
            for key, path, expected in cases:
                env.assertEqual(_count_from_every_caller(con, key, path), [expected] * 5,
                                message='%s %s maxmemory=%d' % (key, path, maxmemory))
    finally:
        con.execute_command('CONFIG', 'SET', 'maxmemory', 0)
        con.execute_command('FUNCTION', 'DELETE', 'json_count_test')

    # Lua receives a number on both protocols. A RESP3 boolean would reach a script as a Lua boolean.
    for key, path, _ in cases:
        for resp in (2, 3):
            script = 'redis.setresp(%d); return type(redis.call("JSON.COUNT", KEYS[1], ARGV[1]))' % resp
            env.expect('EVAL', script, 1, key, path).equal('number')

    # A transaction sees writes queued before COUNT, and a COUNT error does not abort it.
    with con.pipeline(transaction=True) as pipe:
        pipe.execute_command('JSON.DEL', 'doc', '$.a')
        pipe.execute_command('JSON.COUNT', 'doc', '$.a')
        pipe.execute_command('JSON.SET', '{doc}new', '$', '{}')
        pipe.execute_command('JSON.COUNT', '{doc}new', '$')
        pipe.execute_command('JSON.COUNT', 'doc', '$.a + 1')
        pipe.execute_command('JSON.COUNT', 'doc', '$')
        res = pipe.execute(raise_on_error=False)
    env.assertEqual(res[:4] + res[5:], [1, 0, 'OK', 1, 1])
    env.assertContains('projection', str(res[4]))


def test_json_count_acl_key_patterns():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    env.expect('JSON.SET', 'other', '$', '{"a":1}').ok()
    env.expect('ACL', 'SETUSER', 'count_user', 'on', '>pw', 'resetkeys', '~doc*', '+@read').ok()
    try:
        env.expect('AUTH', 'count_user', 'pw').true()
        env.expect('JSON.COUNT', 'doc', '$.a').equal(1)
        env.expect('JSON.COUNT', 'doc_missing', '$').equal(0)
        # A key outside the user's patterns is refused whether it exists or not.
        for key in ['other', 'missing']:
            env.expect('JSON.COUNT', key, '$').error().contains('No permissions to access a key')
    finally:
        env.expect('AUTH', 'default', '').true()
        env.cmd('ACL', 'DELUSER', 'count_user')


def test_json_count_client_tracking():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    con.execute_command('JSON.SET', 'doc', '$', '{"a":1}')
    for key in ['missing', 'untracked']:
        con.execute_command('DEL', key)
    sub = con.pubsub()
    sub.subscribe('__redis__:invalidate')
    env.assertEqual(sub.get_message(timeout=1)['type'], 'subscribe')
    tracked = redis.Redis(connection_pool=con.connection_pool, single_connection_client=True)
    try:
        tracked.execute_command('CLIENT', 'TRACKING', 'ON', 'REDIRECT', con.client_list(_type='pubsub')[0]['id'])
        env.assertEqual(tracked.execute_command('JSON.COUNT', 'doc', '$.a'), 1)
        # The missing key is tracked too, so a client caching the 0 hears when the key appears.
        env.assertEqual(tracked.execute_command('JSON.COUNT', 'missing', '$'), 0)
        for key in ['untracked', 'doc', 'missing']:
            con.execute_command('JSON.SET', key, '$', '1')
        for key in ['doc', 'missing']:
            msg = sub.get_message(timeout=1)
            env.assertEqual(msg and msg['data'], [key])
        env.assertIsNone(sub.get_message(timeout=0.2))
    finally:
        tracked.close()
        sub.close()


def test_json_count_on_replica():
    env = Env(decodeResponses=True)
    if not env.useSlaves:
        env.skip()
    env.skipOnCluster()
    master, replica = env.getConnection(), env.getSlaveConnection()
    master.execute_command('FLUSHALL')
    master.execute_command('DEBUG', 'SET-ACTIVE-EXPIRE', 0)
    # Wait for the link first, so the writes below reach the replica as commands, not in a full sync.
    env.assertEqual(master.execute_command('WAIT', 1, 10000), 1)
    try:
        master.execute_command('JSON.SET', 'doc', '$', json.dumps(DOC))
        master.execute_command('JSON.SET', 'expired', '$', '{"a":1}')
        master.execute_command('PEXPIRE', 'expired', 1)
        master.execute_command('JSON.COUNT', 'doc', '$')
        env.assertEqual(master.execute_command('WAIT', 1, 10000), 1)
        time.sleep(0.01)
        # JSON.COUNT is not propagated.
        replica_stats = replica.execute_command('INFO', 'commandstats')
        env.assertContains('cmdstat_json.set', replica_stats)
        env.assertNotContains('cmdstat_json.count', replica_stats)
        for path, expected in PATHS:
            env.assertEqual(replica.execute_command('JSON.COUNT', 'doc', path), expected, message=path)
        env.assertEqual(replica.execute_command('JSON.COUNT', 'missing', '$'), 0)
        # The replica keeps the expired key until the primary sends its DEL, but reports it missing.
        env.assertEqual(replica.execute_command('DBSIZE'), 2)
        env.assertEqual(replica.execute_command('JSON.COUNT', 'expired', '$'), 0)
    finally:
        master.execute_command('DEBUG', 'SET-ACTIVE-EXPIRE', 1)


def _assert_count(env, key, path, expected):
    matches = json.loads(env.cmd('JSON.GET', key, path))
    env.assertEqual(len(matches), expected, message='JSON.GET ' + path[:60])
    env.assertEqual(env.cmd('JSON.COUNT', key, path), expected, message='JSON.COUNT ' + path[:60])


def test_json_count_deep_documents():
    env = Env(decodeResponses=True)
    # 127 nesting levels: the deepest document JSON.SET accepts.
    depth = 127
    env.expect('JSON.SET', 'deep_arr', '$', '[' * depth + '1' + ']' * depth).ok()
    env.expect('JSON.SET', 'deep_obj', '$', '{"a":' * (depth - 1) + '{"leaf":1}' + '}' * (depth - 1)).ok()
    leaf_arr, leaf_obj = '$' + '[0]' * depth, '$' + '.a' * (depth - 1) + '.leaf'
    for key, path, expected in [
        ('deep_arr', leaf_arr, 1), ('deep_arr', leaf_arr + '[0]', 0), ('deep_arr', '$' + '[-1]' * depth, 1),
        ('deep_arr', '$' + '[*]' * depth, 1), ('deep_arr', '$' + '[*]' * (depth + 1), 0),
        ('deep_arr', '$..[?(@ == 1)]', 1), ('deep_arr', '$..[?(@ == 2)]', 0),
        ('deep_obj', leaf_obj, 1), ('deep_obj', leaf_obj + '.x', 0),
        ('deep_obj', '$' + '.*' * depth, 1), ('deep_obj', '$' + '.*' * (depth + 1), 0),
        ('deep_obj', '$..leaf', 1), ('deep_obj', '$..nothing', 0),
        ('deep_obj', '$..[?(@.leaf == 1)]', 1), ('deep_obj', '$..[?(@.leaf == 2)]', 0),
    ]:
        _assert_count(env, key, path, expected)


def test_json_count_wide_documents():
    env = Env(decodeResponses=True)
    n = 20000
    doc = {'arr': list(range(n)), 'obj': {'k%d' % i: i for i in range(n)}}
    env.expect('JSON.SET', 'wide', '$', json.dumps(doc)).ok()
    last = n - 1
    for path, expected in [
        ('$.arr[%d]' % last, 1), ('$.arr[%d]' % n, 0), ('$.arr[-%d]' % n, 1), ('$.arr[*]', n),
        ('$.arr[%d:]' % last, 1), ('$.arr[%d:]' % n, 0), ('$.arr[0:%d:%d]' % (n, last), 2),
        # Filters with one match (at either end of the array) and with none.
        ('$.arr[?(@ == 0)]', 1), ('$.arr[?(@ == %d)]' % last, 1), ('$.arr[?(@ < 0)]', 0),
        ('$.obj.k%d' % last, 1), ('$.obj.k%d' % n, 0), ('$.obj.*', n),
        ('$.obj[?(@ == 0)]', 1), ('$.obj[?(@ == %d)]' % last, 1), ('$.obj[?(@ < 0)]', 0),
        ('$..k%d' % last, 1), ('$..nothing', 0),
    ]:
        _assert_count(env, 'wide', path, expected)
