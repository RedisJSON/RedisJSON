import json
import time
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
    ('$.arr[*]', 1), ('$.empty_arr[*]', 0), ('$.empty_obj.*', 0), ('$.a[*]', 0), ('$.str[*]', 0),
    ('$.arr[0:0]', 0), ('$.arr[5:9]', 0), ('$.arr[1:]', 1), ('$.arr[::2]', 1),
    ("$['a','missing']", 1), ("$['missing','a']", 1), ("$['missing','missing2']", 0),
    ('$.arr[0,99]', 1), ('$.arr[99,100]', 0),
    ('$.obj.k[?(@.v == null)]', 1), ('$.obj.k[?(@.v == 2)]', 0), ('$.obj.k[?(@.v)]', 1), ('$.obj.k[?(@.w)]', 0),
    ('$.arr[?(@ > 2)]', 1), ('$.arr[?(@ > 3)]', 0), ('$.obj.k[?count(@.*) == 1]', 1),
    ("$.obj.k[?match(@.v, '1')]", 0),
    ('$..y', 1), ('$..deeper', 1), ('$..nothing', 0), ('$..*', 1), ('$.empty_obj..*', 0),
    ('$.nested[0][*]', 0), ('$.nested[*].deep', 1), ('$.*', 1), ('$[*]', 1),
    ('$["it\'s"]', 1),
]


def test_json_exist_matches():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        env.expect('JSON.SET', 'doc', '$', json.dumps(
            {'items': [None, False, 0, '', [], {}], 'nested': {'x': 1}})).ok()
        for path in ['$', '$.items[*]', '$.items[0,0]', '.items', '$..x']:
            env.expect('JSON.EXIST', 'doc', path).equal(1)
        for index in range(6):
            env.expect('JSON.EXIST', 'doc', '$.items[%d]' % index).equal(1)
        for path in ['$.absent', '$.items[99]', '$.items[?(@ == 42)]', '$..missing']:
            env.expect('JSON.EXIST', 'doc', path).equal(0)
        env.expect('JSON.EXIST', 'missing', '$').equal(0)
        env.expect('EXISTS', 'missing').equal(0)


def test_json_exist_agrees_with_json_get():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        env.expect('JSON.SET', 'doc', '$', json.dumps(DOC)).ok()
        for path, expected in PATHS:
            matches = json.loads(env.cmd('JSON.GET', 'doc', path))
            env.assertEqual(int(len(matches) > 0), expected, message='JSON.GET ' + path)
            env.assertEqual(env.cmd('JSON.EXIST', 'doc', path), expected, message='JSON.EXIST ' + path)


def test_json_exist_legacy_paths():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', json.dumps(DOC)).ok()
    for path in ['.', 'a', '.a', '.null', '.obj.x.y', 'obj.x', '..y', '.arr[-1]', '.arr[*]', '["a"]']:
        env.expect('JSON.EXIST', 'doc', path).equal(1)
    # Legacy JSON.GET fails on these paths; JSON.EXIST answers 0.
    for path in ['.missing', 'missing', '.a.b', '.arr[99]', '.obj.x.nope', '.empty_arr[*]']:
        env.expect('JSON.EXIST', 'doc', path).equal(0)
        env.expect('JSON.GET', 'doc', path).raiseError().contains('does not exist')


def test_json_exist_replies_integer_on_resp3():
    env = Env(protocol=3, decodeResponses=True)
    # This client decodes a RESP3 boolean as bool, so the type check below can fail.
    env.assertTrue(env.cmd('EVAL', 'redis.setresp(3); return true', 0) is True)
    env.expect('JSON.SET', 'doc', '$', '{"a":null}').ok()
    for key, path, expected in [('doc', '$.a', 1), ('doc', '$.b', 0), ('missing', '$', 0)]:
        reply = env.cmd('JSON.EXIST', key, path)
        env.assertEqual(type(reply), int, message=path)
        env.assertEqual(reply, expected, message=path)


def test_json_exist_errors():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"a":1,"arr":[1],"obj":{"x":1}}').ok()
    for key in ['doc', 'missing']:
        for path in ['$[', '', '$.', '$..', '$.a[', '$[?(@.a ==)]', '$.arr[1.5]']:
            env.expect('JSON.EXIST', key, path).raiseError()
        for path in ['$.a + 1', '-$.a', '$.arr.length()', '$.obj.keys()', '$.obj~', '$.arr.append(2)']:
            env.expect('JSON.EXIST', key, path).raiseError().contains('projection')
        env.expect('JSON.EXIST', key, b'$.\xff').raiseError().contains('UTF-8')
    env.cmd('SET', 'string', 'value')
    env.cmd('HSET', 'hash', 'f', 'v')
    env.cmd('RPUSH', 'list', 'v')
    env.cmd('SADD', 'set', 'v')
    env.cmd('ZADD', 'zset', 1, 'v')
    env.cmd('XADD', 'stream', '*', 'f', 'v')
    for key in ['string', 'hash', 'list', 'set', 'zset', 'stream']:
        env.expect('JSON.EXIST', key, '$').raiseError().contains('wrong Redis type')
    # Unsupported options are rejected, not ignored.
    for args in [(), ('doc',), ('doc', '$', '$'), ('doc', '$', 'COUNT'), ('doc', '$', 'FORMAT', 'STRING')]:
        env.expect('JSON.EXIST', *args).raiseError().contains('wrong number of arguments')


def test_json_exist_is_read_only():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    env.expect('PEXPIRE', 'doc', 100000).equal(1)
    expire_at = env.cmd('PEXPIRETIME', 'doc')
    for key in ['doc', 'missing']:
        for path in ['$', '$.a', '$.missing', '.missing']:
            env.cmd('JSON.EXIST', key, path)
        for path in ['$.a + 1', '$[']:
            env.expect('JSON.EXIST', key, path).raiseError()
    env.expect('JSON.GET', 'doc', '$').equal('[{"a":1}]')
    env.expect('PEXPIRETIME', 'doc').equal(expire_at)
    env.expect('EXISTS', 'missing').equal(0)

    env.expect('JSON.SET', 'short', '$', '{"a":1}').ok()
    env.expect('PEXPIRE', 'short', 1).equal(1)
    time.sleep(0.01)
    env.expect('JSON.EXIST', 'short', '$').equal(0)


def test_json_exist_getkeys():
    env = Env(decodeResponses=True)
    env.expect('COMMAND GETKEYS', 'JSON.EXIST', 'doc', '$').equal(['doc'])
