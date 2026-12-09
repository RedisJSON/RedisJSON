import json
import re
import time
import redis
from RLTest import Env
from test_json_exist import DOC, PATHS as EXIST_PATHS

# RFC 9535 normalized path: `$` then `[<non-negative index>]` or `['<name>']` segments.
NORMALIZED = re.compile(r"\$(?:\[(?:0|[1-9][0-9]*|'(?:[^'\\]|\\.)*')\])*")

DOCS = {
    'doc': DOC,
    'arr': [10, 20, 30, 40],
    'nested': {'a': {'a': {'a': 1}}, 'x': [{'a': 2}]},
    'items': {'items': [{'price': 1}, 5, 'x', None, [1], {'price': None}, {}]},
}

# (key, path, expected paths): negative indexes, duplicates, recursive descent and
# matches that skip elements of the wrong type.
EXPECTED = [
    ('arr', '$[-1]', ['$[3]']),
    # A negative index past the start selects element 0, as in JSON.GET.
    ('arr', '$[-5]', ['$[0]']),
    ('arr', '$[-2:]', ['$[2]', '$[3]']),
    ('arr', '$[1:3]', ['$[1]', '$[2]']),
    ('arr', '$[0,0]', ['$[0]', '$[0]']),
    ('arr', '$[-1,-1,0]', ['$[3]', '$[3]', '$[0]']),
    ('arr', '$[?@ > 15]', ['$[1]', '$[2]', '$[3]']),
    ('arr', '$[100]', []),
    ('nested', '$["a","a"]', ["$['a']", "$['a']"]),
    ('nested', '$..a', ["$['a']", "$['a']['a']", "$['a']['a']['a']", "$['x'][0]['a']"]),
    ('nested', '$..a.a', ["$['a']['a']", "$['a']['a']['a']"]),
    ('nested', '$..[0]', ["$['x'][0]"]),
    ('nested', '$..*..a', ["$['a']['a']", "$['a']['a']['a']", "$['x'][0]['a']", "$['a']['a']['a']", "$['x'][0]['a']"]),
    ('items', '$.items[*].price', ["$['items'][0]['price']", "$['items'][5]['price']"]),
    ('items', '$..price', ["$['items'][0]['price']", "$['items'][5]['price']"]),
    ('items', '$.items[*][0]', ["$['items'][4][0]"]),
    ('items', '$.items[*].*', ["$['items'][0]['price']", "$['items'][4][0]", "$['items'][5]['price']"]),
    ('items', '$.items[?(@.price == null)].price', ["$['items'][5]['price']"]),
]


def error_of(env, *args):
    try:
        env.cmd(*args)
    except redis.ResponseError as e:
        return str(e).replace(args[0].lower(), '<command>')
    return None


def check_paths(protocol):
    env = Env(protocol=protocol, decodeResponses=True)
    key = 'paths{test}'
    doc = {'items': [{'price': 10}, {'name': 'missing'}, {'price': None}, {'price': 30}],
           'a.b': {'0': 'numeric member'}, 'quote"slash\\': 7, '$a': 8, 'שלום': 9}
    env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
    def paths(*args):
        return json.loads(env.cmd('JSON.PATH', key, *args))
    env.assertEqual(paths(), ['$'])
    env.assertEqual(paths('$'), ['$'])
    expected = ["$['items'][0]['price']", "$['items'][2]['price']", "$['items'][3]['price']"]
    env.assertEqual(paths('$.items[*].price'), expected)
    for legacy in ['.', '.items[*].price', 'items', '$a']:
        for target in [key, 'missing{test}']:
            env.expect('JSON.PATH', target, legacy).raiseError().contains('legacy')
        env.expect('JSON.PATH', key, '$', legacy).raiseError().contains('legacy')
    env.assertEqual(paths('$["$a"]'), ["$['$a']"])
    env.expect('JSON.GET', key, '.items[*].price').equal('10')
    env.expect('JSON.GET', key, '$a').equal('8')
    env.assertEqual(paths('$.items[3,0,3].price'), [expected[2], expected[0], expected[2]])
    env.assertEqual(paths('$.items[?(@.price > 15)].price'), [expected[2]])
    env.assertEqual(paths('$.absent'), [])
    env.expect('JSON.PATH', 'missing{test}', '$').equal(None)
    env.cmd('SET', 'string{test}', 'x')
    env.expect('JSON.PATH', 'string{test}', '$').raiseError().contains('wrong Redis type')
    env.expect('JSON.PATH').raiseError().contains('wrong number')
    env.expect('JSON.PATH', key, '$[').raiseError()
    for projection in ['$.items[0].price + 1', '$.absent + 1']:
        formats = [()] if protocol == 2 else [(), ('FORMAT', 'EXPAND'), ('FORMAT', 'EXPAND1')]
        for options in formats:
            for queries in [(projection,), ('$.items[*].price', projection), (projection, '$')]:
                env.expect('JSON.PATH', key, *options, *queries).raiseError().contains('projection')
                # Like GET, a missing key returns null before projection validation.
                env.expect('JSON.PATH', 'missing{test}', *options, *queries).equal(None)
    # Value-returning reads still support computed results.
    env.expect('JSON.GET', key, '$.items[0].price + 1').equal('[11]')
    env.assertEqual(paths('$.items[0].price', '$.absent'), {'$.items[0].price': [expected[0]], '$.absent': []})
    env.assertEqual(paths('$.items[*].price', '$.items[*].price'), {'$.items[*].price': expected})
    env.assertEqual(paths('INDENT', '  ', 'NEWLINE', '\n', 'SPACE', ' ', '$.items[*].price'), expected)
    for command in ['JSON.GET', 'JSON.PATH']:
        env.expect(command, key, 'FORMAT', 'STRINGS', '$').raiseError()
    for query in ['$.items[*].price', '$.items[3,0,3].price', '$["a.b"]["0"]', '$.*', '$..price']:
        locations = paths(query)
        values = json.loads(env.cmd('JSON.GET', key, query))
        env.assertEqual(len(locations), len(values))
        for path, value in zip(locations, values):
            env.assertEqual(json.loads(env.cmd('JSON.GET', key, path)), [value])
    if protocol == 3:
        env.expect('JSON.PATH', key, 'FORMAT', 'EXPAND', '.items[*].price').raiseError().contains('legacy')
        env.expect('JSON.PATH', key, 'FORMAT', 'EXPAND').equal([['$']])
        env.expect('JSON.PATH', key, 'FORMAT', 'EXPAND', '$.items[*].price', '$.absent').equal([expected, []])
        env.expect('JSON.PATH', key, 'FORMAT', 'EXPAND1', '$.items[*].price').equal([[json.dumps(p) for p in expected]])
    else:
        env.expect('JSON.PATH', key, 'FORMAT', 'EXPAND', '$').raiseError()
    pipe = env.getConnection().pipeline(transaction=True)
    pipe.execute_command('JSON.PATH', key, '$.items[*].price')
    pipe.execute_command('JSON.GET', key, '$.items[*].price')
    locations, values = pipe.execute()
    env.assertEqual(list(zip(json.loads(locations), json.loads(values))), list(zip(expected, [10, None, 30])))
    env.assertEqual(env.cmd('COMMAND GETKEYS', 'JSON.PATH', key, '$'), [key])


def test_json_path_resp2():
    check_paths(2)


def test_json_path_resp3():
    check_paths(3)



def test_json_path_normalized_names():
    env = Env(decodeResponses=True)
    key = 'normalized{test}'
    cases = [
        ('', "$['']"),
        ('name', "$['name']"),
        ('a"b', "$['a\"b']"),
        ("it's", r"$['it\'s']"),
        ('a\\b', r"$['a\\b']"),
        ('שלום😀/\u007f\u0085\u2028', "$['שלום😀/\u007f\u0085\u2028']"),
        # JSONPath syntax inside a member name stays literal.
        ('[', "$['[']"), (']', "$[']']"), ('[0]', "$['[0]']"), ("a['b']", r"$['a[\'b\']']"),
        ('*', "$['*']"), ('..', "$['..']"), (',', "$[',']"), (':', "$[':']"), ('?', "$['?']"), ('@', "$['@']"),
        (' sp', "$[' sp']"),
    ]
    short_escapes = {8: r'\b', 9: r'\t', 10: r'\n', 12: r'\f', 13: r'\r'}
    for code in range(32):
        escaped = short_escapes.get(code, f'\\u{code:04x}')
        cases.append((chr(code), "$['" + escaped + "']"))
    for name, expected in cases:
        env.expect('JSON.SET', key, '$', json.dumps({name: 1})).ok()
        env.assertEqual(json.loads(env.cmd('JSON.PATH', key, '$.*')), [expected])
        # Control-character escapes are not decoded by the current path parser, and it
        # skips a leading space inside quotes.
        if not any(ord(c) < 32 for c in name) and not name.startswith(' '):
            env.expect('JSON.GET', key, expected).equal('[1]')


def test_json_path_agrees_with_json_get():
    corpus = [('doc', path) for path, _ in EXIST_PATHS] + [(key, path) for key, path, _ in EXPECTED]
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        for key, doc in DOCS.items():
            env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
        for key, path in corpus:
            message = '%s %s' % (key, path)
            locations = json.loads(env.cmd('JSON.PATH', key, path))
            values = json.loads(env.cmd('JSON.GET', key, path))
            env.assertEqual(len(locations), len(values), message=message)
            for location, value in zip(locations, values):
                env.assertTrue(NORMALIZED.fullmatch(location) is not None, message=message + ' ' + location)
                env.assertEqual(json.loads(env.cmd('JSON.GET', key, location)), [value], message=message + ' ' + location)
        for path, expected in EXIST_PATHS:
            env.assertEqual(int(len(json.loads(env.cmd('JSON.PATH', 'doc', path))) > 0), expected, message=path)
        for key, path, expected in EXPECTED:
            env.assertEqual(json.loads(env.cmd('JSON.PATH', key, path)), expected, message='%s %s' % (key, path))


def test_json_path_member_order():
    env = Env(decodeResponses=True)

    def check():
        names = env.cmd('JSON.OBJKEYS', 'obj', '$')[0]
        env.assertEqual(json.loads(env.cmd('JSON.PATH', 'obj', '$.*')), ["$['%s']" % name for name in names])

    env.expect('JSON.SET', 'obj', '$', '{"z":1,"a":2,"m":3}').ok()
    check()
    env.expect('JSON.SET', 'obj', '$.a', '9').ok()
    check()
    env.expect('JSON.DEL', 'obj', '$.z').equal(1)
    env.expect('JSON.SET', 'obj', '$.z', '1').ok()
    check()
    env.expect('JSON.MERGE', 'obj', '$', '{"a":null,"q":5}').ok()
    check()


def test_json_path_match_semantics():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"null":null,"empty_arr":[],"empty_obj":{}}').ok()
    # A stored null is a match, a missing member is not.
    for path, expected in [('$.null', ["$['null']"]), ('$.missing', []), ('$.null.x', []),
                           ('$.empty_arr[*]', []), ('$.empty_obj.*', []), ('$.empty_obj..*', [])]:
        env.assertEqual(json.loads(env.cmd('JSON.PATH', 'doc', path)), expected, message=path)
    for root in ['5', '1.5', '"s"', 'null', 'true', '[]', '{}']:
        env.expect('JSON.SET', 'root', '$', root).ok()
        for args, expected in [((), ['$']), (('$',), ['$']), (('$.*',), []), (('$[0]',), []), (('$..*',), [])]:
            env.assertEqual(json.loads(env.cmd('JSON.PATH', 'root', *args)), expected, message=root + ' ' + repr(args))


def test_json_path_reply_shapes():
    found = ["$['a'][0]", "$['a'][1]", "$['a'][2]"]
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        env.expect('JSON.SET', 'doc', '$', '{"a":[1,2,null],"s":"x"}').ok()
        for options in [()] + ([('FORMAT', 'STRING')] if protocol == 3 else []):
            def paths(*args):
                return json.loads(env.cmd('JSON.PATH', 'doc', *options, *args))
            # One path: a JSON array. Several: a JSON object keyed by input path, so a
            # repeated input path appears once.
            env.assertEqual(paths('$.a[*]'), found)
            env.assertEqual(paths('$.none'), [])
            env.assertEqual(paths('$.a[*]', '$.none', '$.a[*]'), {'$.a[*]': found, '$.none': []})
            # NOESCAPE is accepted and ignored, as in JSON.GET.
            env.assertEqual(paths('NOESCAPE', '$.a[*]'), found)
            env.assertEqual(paths('$.a[*]', 'NOESCAPE'), found)
            env.expect('JSON.PATH', 'missing', *options, '$').equal(None)
            env.expect('JSON.PATH', 'missing', *options, '$', '$.a').equal(None)
        env.expect('JSON.PATH', 'doc', 'INDENT', '\t', 'NEWLINE', '\n', 'SPACE', ' ', '$.a[0:2]') \
            .equal('[\n\t"$[\'a\'][0]",\n\t"$[\'a\'][1]"\n]')
        if protocol == 2:
            # As in JSON.GET, RESP2 accepts FORMAT after a path and ignores it.
            for reply_format in ['EXPAND', 'EXPAND1']:
                env.assertEqual(json.loads(env.cmd('JSON.PATH', 'doc', '$.a[*]', 'FORMAT', reply_format)), found)
        else:
            # EXPAND: one array of paths per input path, in input order, repeats kept.
            env.expect('JSON.PATH', 'doc', 'FORMAT', 'EXPAND', '$.a[*]', '$.none', '$.a[0]', '$.a[0]') \
                .equal([found, [], found[:1], found[:1]])
            # EXPAND1: the same, with each path JSON-encoded.
            encoded = [json.dumps(p) for p in found]
            env.expect('JSON.PATH', 'doc', 'FORMAT', 'EXPAND1', '$.a[*]', '$.none', '$.a[0]', '$.a[0]') \
                .equal([encoded, [], encoded[:1], encoded[:1]])
            for reply_format in ['EXPAND', 'EXPAND1']:
                env.expect('JSON.PATH', 'missing', 'FORMAT', reply_format, '$').equal(None)


def test_json_path_parses_options_like_json_get():
    options = [
        ('FORMAT', 'STRING', '$'), ('FORMAT', 'EXPAND', '$'), ('FORMAT', 'EXPAND1', '$'), ('FORMAT', 'EXPAND'),
        ('$', 'FORMAT', 'EXPAND'), ('$', 'FORMAT', 'EXPAND1'), ('format', 'expand', '$'), ('FORMAT', 'STRINGS', '$'),
        ('FORMAT', 'BOGUS', '$'), ('$', 'FORMAT', 'BOGUS'), ('FORMAT',), ('$', 'FORMAT'),
        ('INDENT',), ('$', 'INDENT'), ('NEWLINE',), ('SPACE',), ('$', 'SPACE'), ('indent', '  ', '$'),
        ('INDENT', '\t', 'NEWLINE', '\n', 'SPACE', ' ', '$'), ('NOESCAPE', '$'), ('$', 'NOESCAPE'),
    ]
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
        for args in options:
            for key in ['doc', 'missing']:
                env.assertEqual(error_of(env, 'JSON.PATH', key, *args), error_of(env, 'JSON.GET', key, *args),
                                message='RESP%d %s %r' % (protocol, key, args))


def test_json_path_errors():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"a":1,"arr":[1],"obj":{"x":1}}').ok()
    env.expect('JSON.PATH').raiseError().contains('wrong number of arguments')
    for key, command in [('string', ('SET', 'string', 'v')), ('hash', ('HSET', 'hash', 'f', 'v')),
                         ('list', ('RPUSH', 'list', 'v')), ('set', ('SADD', 'set', 'v')),
                         ('zset', ('ZADD', 'zset', 1, 'v')), ('stream', ('XADD', 'stream', '*', 'f', 'v'))]:
        env.cmd(*command)
        env.expect('JSON.PATH', key).raiseError().contains('wrong Redis type')
        env.expect('JSON.PATH', key, '$.a').raiseError().contains('wrong Redis type')
    # Legacy paths are refused before the key is read.
    for path in ['', '.', 'a', '.a', '$a', '["a"]', '..a', '.arr[*]', 'a + 1']:
        for key in ['doc', 'missing', 'string']:
            env.expect('JSON.PATH', key, path).raiseError().contains('legacy')
            env.expect('JSON.PATH', key, '$', path).raiseError().contains('legacy')
    # Invalid paths fail like JSON.GET, also when other paths are valid. Like JSON.GET, a
    # missing key returns null before the path is compiled.
    for path in ['$[', '$.', '$..', '$.a[', '$[?(@.a ==)]', '$.arr[1.5]', '$[::-1]']:
        error = error_of(env, 'JSON.GET', 'doc', path)
        env.assertTrue(error is not None, message=path)
        env.assertEqual(error_of(env, 'JSON.PATH', 'doc', path), error, message=path)
        env.assertEqual(error_of(env, 'JSON.PATH', 'doc', '$', path), error, message=path)
        env.expect('JSON.PATH', 'missing', path).equal(None)
    for path in ['$.a + 1', '-$.a', '$.arr.length()', '$.obj.keys()', '$.obj~', '$.arr.append(2)']:
        env.expect('JSON.PATH', 'doc', path).raiseError().contains('projection')
        env.expect('JSON.PATH', 'doc', '$', path).raiseError().contains('projection')
        env.expect('JSON.PATH', 'missing', path).equal(None)


def test_json_path_is_read_only():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    con.execute_command('JSON.SET', 'doc', '$', '{"a":1}')
    con.execute_command('PEXPIRE', 'doc', 100000)
    expire_at = con.execute_command('PEXPIRETIME', 'doc')
    dirty = con.info('persistence')['rdb_changes_since_last_save']
    for key in ['doc', 'missing']:
        for args in [(), ('$',), ('$.a', '$.missing'), ('$[',), ('$.a + 1',), ('.a',)]:
            try:
                con.execute_command('JSON.PATH', key, *args)
            except redis.ResponseError:
                pass
    env.assertEqual(con.info('persistence')['rdb_changes_since_last_save'], dirty)
    env.assertEqual(con.execute_command('JSON.GET', 'doc', '$'), '[{"a":1}]')
    env.assertEqual(con.execute_command('PEXPIRETIME', 'doc'), expire_at)
    env.assertEqual(con.execute_command('EXISTS', 'missing'), 0)

    con.execute_command('JSON.SET', 'short', '$', '{"a":1}')
    con.execute_command('PEXPIRE', 'short', 1)
    time.sleep(0.01)
    env.assertEqual(con.execute_command('JSON.PATH', 'short', '$'), None)


def test_json_path_under_maxmemory():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    con.execute_command('JSON.SET', 'doc', '$', '{"a":1}')
    try:
        # JSON.PATH is not deny-oom, so it keeps answering while writes are refused.
        con.execute_command('CONFIG', 'SET', 'maxmemory', 1)
        env.expect('JSON.SET', 'doc', '$.b', '1').error().contains('maxmemory')
        env.assertEqual(con.execute_command('JSON.PATH', 'doc', '$.a'), '["$[\'a\']"]')
        env.assertEqual(con.execute_command('JSON.PATH', 'missing', '$'), None)
    finally:
        con.execute_command('CONFIG', 'SET', 'maxmemory', 0)


def test_json_path_is_not_replicated():
    env = Env(decodeResponses=True)
    if not env.useSlaves:
        env.skip()
    env.skipOnCluster()
    master, replica = env.getConnection(), env.getSlaveConnection()
    # Wait for the link first, so the writes below reach the replica as commands, not in a full sync.
    env.assertEqual(master.execute_command('WAIT', 1, 10000), 1)
    replica.execute_command('CONFIG', 'RESETSTAT')
    master.execute_command('JSON.SET', 'doc', '$', '{"a":1}')
    for key in ['doc', 'missing']:
        for args in [(), ('$.a', '$.missing'), ('$[',)]:
            try:
                master.execute_command('JSON.PATH', key, *args)
            except redis.ResponseError:
                pass
    master.execute_command('JSON.SET', 'doc', '$.b', '2')
    env.assertEqual(master.execute_command('WAIT', 1, 10000), 1)
    replica_stats = replica.execute_command('INFO', 'commandstats')
    env.assertContains('cmdstat_json.set', replica_stats)
    env.assertNotContains('cmdstat_json.path', replica_stats)
