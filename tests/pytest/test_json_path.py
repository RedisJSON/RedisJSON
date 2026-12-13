import json
import random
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

CORPUS = [('doc', path) for path, _ in EXIST_PATHS] + [(key, path) for key, path, _ in EXPECTED]


def error_of(env, *args):
    try:
        env.cmd(*args)
    except redis.ResponseError as e:
        return str(e).replace(args[0].lower(), '<command>')
    return None


def check_read_invalid_utf8(protocol):
    env = Env(protocol=protocol, decodeResponses=True)
    key = 'utf8{test}'
    env.expect('JSON.SET', key, '$', '{"a":1,"b":2}').ok()
    for command in ['JSON.GET', 'JSON.PATH']:
        for args in [(b'$.\xff',), (b'\xff', '$.a'),
                     ('$.a', b'\xff'), ('$.a', b'\xff', '$.b')]:
            env.expect(command, key, *args).raiseError().contains("Couldn't parse as UTF-8 string")
        for option in ['INDENT', 'NEWLINE', 'SPACE', 'FORMAT']:
            env.expect(command, key, '$.a', option, b'\xff').raiseError().contains("Couldn't parse as UTF-8 string")
    env.assertEqual(json.loads(env.cmd('JSON.GET', key, '$.a', '$.c', '$.b')), {'$.a': [1], '$.c': [], '$.b': [2]})
    env.assertEqual(json.loads(env.cmd('JSON.PATH', key, '$.a', '$.c', '$.b')), {'$.a': ["$['a']"], '$.c': [], '$.b': ["$['b']"]})


def test_read_invalid_utf8_resp2():
    check_read_invalid_utf8(2)


def test_read_invalid_utf8_resp3():
    check_read_invalid_utf8(3)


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
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        for key, doc in DOCS.items():
            env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
        for key, path in CORPUS:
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


def test_json_path_on_replica():
    env = Env(decodeResponses=True)
    if not env.useSlaves:
        env.skip()
    env.skipOnCluster()
    master, replica = env.getConnection(), env.getSlaveConnection()
    # Wait for the link first, so the writes below reach the replica as commands, not in a full sync.
    env.assertEqual(master.execute_command('WAIT', 1, 10000), 1)
    replica.execute_command('CONFIG', 'RESETSTAT')
    for key, doc in DOCS.items():
        master.execute_command('JSON.SET', key, '$', json.dumps(doc))
    queries = CORPUS + [('missing', '$')]
    for key, path in queries:
        master.execute_command('JSON.PATH', key, path)
    for key in ['doc', 'missing']:
        for args in [(), ('$.a', '$.missing'), ('$[',)]:
            try:
                master.execute_command('JSON.PATH', key, *args)
            except redis.ResponseError:
                pass
    master.execute_command('JSON.SET', 'doc', '$.b', '2')
    env.assertEqual(master.execute_command('WAIT', 1, 10000), 1)
    # JSON.PATH is not propagated.
    replica_stats = replica.execute_command('INFO', 'commandstats')
    env.assertContains('cmdstat_json.set', replica_stats)
    env.assertNotContains('cmdstat_json.path', replica_stats)
    # The read-only replica gives the primary's answers.
    for key, path in queries:
        env.assertEqual(replica.execute_command('JSON.PATH', key, path), master.execute_command('JSON.PATH', key, path),
                        message='%s %s' % (key, path))


def test_json_path_command_info():
    env = Env(decodeResponses=True)
    info = env.cmd('COMMAND', 'INFO', 'json.path')['json.path']
    env.assertEqual(info['arity'], -2)
    env.assertEqual((info['first_key_pos'], info['last_key_pos'], info['step_count']), (1, 1, 1))
    env.assertContains('readonly', info['flags'])
    for flag in ['write', 'denyoom', 'noscript']:
        env.assertNotContains(flag, info['flags'])
    # Cluster clients route by these keys: only the first argument, whatever follows it.
    for args in [('doc',), ('doc', '$'), ('doc', 'FORMAT', 'EXPAND', '$', '$.a'),
                 ('doc', 'INDENT', 'x', 'NEWLINE', 'y', 'SPACE', 'z', '$.a', '$.b'), ('{tag}doc', '$', 'doc')]:
        env.expect('COMMAND GETKEYS', 'JSON.PATH', *args).equal([args[0]])


def test_json_path_acl():
    env = Env(decodeResponses=True)
    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    env.expect('JSON.SET', 'other', '$', '{"a":1}').ok()
    env.expect('ACL', 'SETUSER', 'path_reader', 'on', '>pw', 'resetkeys', '~doc*', '+@read').ok()
    env.expect('ACL', 'SETUSER', 'no_path', 'on', '>pw', 'allkeys', '+@json', '-json.path').ok()
    try:
        env.expect('AUTH', 'path_reader', 'pw').true()
        env.expect('JSON.PATH', 'doc', '$.a').equal('["$[\'a\']"]')
        env.expect('JSON.PATH', 'doc_missing', '$').equal(None)
        # A key outside the user's patterns is refused whether it exists or not.
        for key in ['other', 'missing']:
            env.expect('JSON.PATH', key, '$').error().contains('No permissions to access a key')
        env.expect('AUTH', 'no_path', 'pw').true()
        for key in ['doc', 'missing']:
            env.expect('JSON.PATH', key, '$').error().contains("no permissions to run the 'json.path' command")
        env.expect('JSON.GET', 'doc', '$.a').equal('[1]')
    finally:
        env.expect('AUTH', 'default', '').true()
        env.cmd('ACL', 'DELUSER', 'path_reader', 'no_path')


def test_json_path_pairs_with_other_commands_in_multi():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    doc = {'l': [['x', 'y'], [], None, 's', {'a': 1}, 3, [1, 2, 3]],
           'o': {'n': 1, 'm': {'n': 2.5}, 'k': [{'n': 'str'}, {'n': 4}]}}
    con.execute_command('JSON.SET', 'doc', '$', json.dumps(doc))

    def in_multi(*commands):
        with con.pipeline(transaction=True) as pipe:
            for command in commands:
                pipe.execute_command(*command)
            return pipe.execute(raise_on_error=False)

    # Each reply slot, nil for a wrong type included, belongs to the path in the same position.
    for command, path, extra in [('JSON.ARRLEN', '$.l[*]', ()), ('JSON.ARRINDEX', '$.l[*]', ('1',)),
                                 ('JSON.STRLEN', '$.l[*]', ()), ('JSON.OBJLEN', '$.l[*]', ()),
                                 ('JSON.OBJKEYS', '$.l[*]', ()), ('JSON.TYPE', '$.l[*]', ()),
                                 ('JSON.TYPE', '$..n', ()), ('JSON.ARRLEN', '$..*', ())]:
        message = '%s %s' % (command, path)
        locations, results = in_multi(('JSON.PATH', 'doc', path), (command, 'doc', path, *extra))
        locations = json.loads(locations)
        env.assertEqual(len(locations), len(results), message=message)
        for location, result in zip(locations, results):
            env.assertEqual(con.execute_command(command, 'doc', location, *extra), [result], message=message + ' ' + location)

    # Writes: the NUMINCRBY reply, the DEL count and the SET targets follow the same paths.
    locations, results = in_multi(('JSON.PATH', 'doc', '$..n'), ('JSON.NUMINCRBY', 'doc', '$..n', 10))
    locations, results = json.loads(locations), json.loads(results)
    env.assertEqual(results, [11, 12.5, None, 14])
    for location, result in zip(locations, results):
        env.assertEqual(json.loads(con.execute_command('JSON.GET', 'doc', location)), ['str' if result is None else result])
    locations, _ = in_multi(('JSON.PATH', 'doc', '$.o..n'), ('JSON.SET', 'doc', '$.o..n', '0'))
    for location in json.loads(locations):
        env.assertEqual(con.execute_command('JSON.GET', 'doc', location), '[0]', message=location)
    locations, deleted = in_multi(('JSON.PATH', 'doc', '$..n'), ('JSON.DEL', 'doc', '$..n'))
    env.assertEqual(deleted, len(json.loads(locations)))
    for location in json.loads(locations):
        env.assertEqual(con.execute_command('JSON.GET', 'doc', location), '[]', message=location)

    # Paths are positions: after an insert at the front, they select the shifted elements.
    con.execute_command('JSON.SET', 'arr', '$', '{"a":[10,20,30]}')
    locations, inserted = in_multi(('JSON.PATH', 'arr', '$.a[*]'), ('JSON.ARRINSERT', 'arr', '$.a', 0, '5'))
    env.assertEqual(inserted, [4])
    env.assertEqual([con.execute_command('JSON.GET', 'arr', location) for location in json.loads(locations)],
                    ['[5]', '[10]', '[20]'])

    # JSON.PATH sees writes queued before it, and its error does not abort the transaction.
    res = in_multi(('JSON.SET', 'arr', '$.b', '1'), ('JSON.PATH', 'arr', '$.b'), ('JSON.PATH', 'arr', '$.b + 1'),
                   ('JSON.PATH', 'arr', '$.b'))
    env.assertEqual(res[:2] + res[3:], ['OK', '["$[\'b\']"]', '["$[\'b\']"]'])
    env.assertContains('projection', str(res[2]))


# Examples from the JSON new-API PRD, which proposed J-commands (JARRINDEX, JARRLEN, ...) replying with a map from
# each match's absolute path to its result. That API is not planned; JSON.PATH next to the existing $-path command,
# in one transaction, gives the same map. (command, document, path, arguments, expected (path, result) pairs)
_A = [[1, 2, 3], [2, 3, 4], [3, 4, 5], [4, 5, 6], 7]
_B = [[1, 2, 3], [2, 3, 4], 5]
_MAP = {'a': 1, 'b': 2, 'c': {'d': 3, 'e': 4}}
_NUM = {'a': 'b', 'b': [{'a': 2}, {'a': 5}, {'a': 'c'}]}
_STR = [['a', 'bb', 'ccc', 0], ['d', 'ee', 'fff', 0], 5, 'gggg']
_STR_ALL = ['$[0]', '$[1]', '$[2]', '$[3]', '$[0][0]', '$[0][1]', '$[0][2]', '$[0][3]', '$[1][0]', '$[1][1]', '$[1][2]', '$[1][3]']
_PEOPLE = [{'first': 'f1', 'last': 'l1', 'age': 1}, {'first': 'f2', 'age': 2}, {'last': 'l3', 'age': 3}, {'first': 'f4', 'last': 'l4'}]
NEW_API_EXAMPLES = [
    ('JSON.ARRINDEX', _A, '$.*', ['3'], [('$[0]', 2), ('$[1]', 1), ('$[2]', 0), ('$[3]', -1), ('$[4]', None)]),
    ('JSON.ARRINDEX', _A, '$[1][2]', ['3'], [('$[1][2]', None)]),
    ('JSON.ARRINDEX', _A, '$[1]', ['300'], [('$[1]', -1)]),
    ('JSON.ARRINDEX', _A, '$.no_such_path', ['3'], []),
    ('JSON.ARRINDEX', [1, 2, 3, 4, 5, 8, 7, 6, 5, 4, 3], '$', ['4', '0', '-1'], [('$', 3)]),
    ('JSON.ARRINSERT', _B, '$.*', ['0', '5'], [('$[0]', 4), ('$[1]', 4), ('$[2]', None)]),
    ('JSON.ARRINSERT', _B, '$[1][2]', ['0', '5'], [('$[1][2]', None)]),
    ('JSON.ARRLEN', _B, '$.*', [], [('$[0]', 3), ('$[1]', 3), ('$[2]', None)]),
    ('JSON.ARRLEN', _B, '$.no_such_path', [], []),
    ('JSON.ARRPOP', [[1, 2, 3], [2, 3, 4], [], 5], '$.*', [], [('$[0]', 3), ('$[1]', 4), ('$[2]', None), ('$[3]', None)]),
    ('JSON.ARRPOP', [[1, 2, 3], [2, 3, 4], [], 5], '$[0,1]', [], [('$[0]', 3), ('$[1]', 4)]),
    ('JSON.ARRTRIM', [[], [1], [2, 3], [4, 5, 6], 7], '$.*', ['0', '1'], [('$[0]', 0), ('$[1]', 1), ('$[2]', 2), ('$[3]', 2), ('$[4]', None)]),
    # The PRD's motivating case: without paths, nothing says which member each new length belongs to.
    ('JSON.ARRTRIM', {'c': [1, 2, 3], 'b': [1, 2, 3, 4], 'a': [1, 2, 3, 4, 5]}, '$.*', ['0', '-2'],
     [("$['c']", 2), ("$['b']", 3), ("$['a']", 4)]),
    ('JSON.GET', [[1, 2, 3], {'a': 1, 'b': 2, 'c': 3}, 6, 'abc'], '$.*', [],
     [('$[0]', [1, 2, 3]), ('$[1]', {'a': 1, 'b': 2, 'c': 3}), ('$[2]', 6), ('$[3]', 'abc')]),
    ('JSON.GET', [{'a': 1, 'b': 2}, {'a': 4}, {'b': 6}], '$[0:10]["a","b"]', [],
     [("$[0]['a']", 1), ("$[0]['b']", 2), ("$[1]['a']", 4), ("$[2]['b']", 6)]),
    ('JSON.GET', {'a': 1, 'b': 2}, '$["a", "c", "b", "d"]', [], [("$['a']", 1), ("$['b']", 2)]),
    ('JSON.GET', _PEOPLE, '$.*["first","last","age"]', [],
     [("$[0]['first']", 'f1'), ("$[0]['last']", 'l1'), ("$[0]['age']", 1), ("$[1]['first']", 'f2'), ("$[1]['age']", 2),
      ("$[2]['last']", 'l3'), ("$[2]['age']", 3), ("$[3]['first']", 'f4'), ("$[3]['last']", 'l4')]),
    ('JSON.NUMINCRBY', _NUM, '$.*', ['1'], [("$['a']", None), ("$['b']", None)]),
    ('JSON.NUMINCRBY', _NUM, '$..a', ['1'],
     [("$['a']", None), ("$['b'][0]['a']", 3), ("$['b'][1]['a']", 6), ("$['b'][2]['a']", None)]),
    ('JSON.OBJKEYS', _MAP, '$', [], [('$', ['a', 'b', 'c'])]),
    ('JSON.OBJKEYS', _MAP, '$.*', [], [("$['a']", None), ("$['b']", None), ("$['c']", ['d', 'e'])]),
    ('JSON.OBJLEN', _MAP, '$.*', [], [("$['a']", None), ("$['b']", None), ("$['c']", 2)]),
    ('JSON.STRAPPEND', ['a', 'bb', 'ccc', 5], '$.*', ['"d"'], [('$[0]', 2), ('$[1]', 3), ('$[2]', 4), ('$[3]', None)]),
    ('JSON.STRLEN', _STR, '$..*', [], list(zip(_STR_ALL, [None, None, None, 4, 1, 2, 3, None, 1, 2, 3, None]))),
    ('JSON.TYPE', _STR, '$..*', [], list(zip(_STR_ALL, ['array', 'array', 'integer', 'string'] + ['string'] * 3 + ['integer'] + ['string'] * 3 + ['integer']))),
    ('JSON.TOGGLE', [True, False, True, False, 0], '$.*', [], [('$[0]', False), ('$[1]', True), ('$[2]', False), ('$[3]', True), ('$[4]', None)]),
]


def _slots(command, reply, protocol=2):
    # JSON.GET, and JSON.NUMINCRBY on RESP2, reply with one JSON array; JSON.TYPE on RESP3 wraps its array in another;
    # JSON.ARRPOP JSON-encodes each popped value; JSON.TOGGLE replies 1/0 for each Boolean.
    if isinstance(reply, str):
        reply = json.loads(reply)
    if command == 'JSON.TYPE' and protocol == 3:
        reply = reply[0]
    if command == 'JSON.ARRPOP':
        reply = [None if v is None else json.loads(v) for v in reply]
    if command == 'JSON.TOGGLE':
        reply = [None if v is None else bool(v) for v in reply]
    return reply


def check_new_api_examples(protocol):
    env = Env(protocol=protocol, decodeResponses=True)
    con = env.getConnection()
    # On RESP3, FORMAT EXPAND gives the paths as a native array, like the other commands' replies.
    options = ('FORMAT', 'EXPAND') if protocol == 3 else ()
    for command, doc, path, args, expected in NEW_API_EXAMPLES:
        message = '%s %s %s' % (command, path, args)
        con.execute_command('JSON.SET', 'doc', '$', json.dumps(doc))
        with con.pipeline(transaction=True) as pipe:
            pipe.execute_command('JSON.PATH', 'doc', *options, path)
            pipe.execute_command(command, 'doc', path, *args)
            locations, reply = pipe.execute()
        locations = locations[0] if protocol == 3 else json.loads(locations)
        results = _slots(command, reply, protocol)
        env.assertEqual(len(locations), len(results), message=message)
        env.assertEqual(list(zip(locations, results)), expected, message=message)
    # A Lua script pairs them the same way.
    con.execute_command('JSON.SET', 'doc', '$', json.dumps(_A))
    script = "return {redis.call('JSON.PATH', KEYS[1], ARGV[1]), redis.call('JSON.ARRINDEX', KEYS[1], ARGV[1], ARGV[2])}"
    locations, indexes = env.cmd('EVAL', script, 1, 'doc', '$.*', '3')
    env.assertEqual(list(zip(json.loads(locations), indexes)), [('$[0]', 2), ('$[1]', 1), ('$[2]', 0), ('$[3]', -1), ('$[4]', None)])


def test_json_path_new_api_examples_resp2():
    check_new_api_examples(2)


def test_json_path_new_api_examples_resp3():
    check_new_api_examples(3)


def test_json_path_pairs_with_writes_on_nested_matches():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    # A write works on the nodes JSON.PATH returned before it, even when a parent is changed before its descendants:
    # the reply has one slot per path, in order, and a slot is nil exactly when that node has the wrong type.
    numeric = ('integer', 'number')
    for command, types, doc, args, after in [
        ('JSON.ARRAPPEND', ('array',), [[1, [2]], 'x'], ['9'], [[1, [2, 9], 9], 'x']),
        ('JSON.ARRINSERT', ('array',), [[1, [2]]], ['0', '0'], [[0, 1, [0, 2]]]),
        ('JSON.ARRPOP', ('array',), [[1, [2, 3]], [4]], ['0'], [[[3]], []]),
        ('JSON.ARRTRIM', ('array',), [[1, [2, 3]], [4]], ['0', '0'], [[1], [4]]),
        ('JSON.STRAPPEND', ('string',), {'a': 'x', 'b': {'a': 'y'}, 'c': 1}, ['"!"'], {'a': 'x!', 'b': {'a': 'y!'}, 'c': 1}),
        ('JSON.TOGGLE', ('boolean',), [True, [False], 0], [], [False, [True], 0]),
        ('JSON.NUMINCRBY', numeric, [1, [2.5], 'x'], ['1'], [2, [3.5], 'x']),
        ('JSON.NUMMULTBY', numeric, {'a': 2, 'b': [3, 'x']}, ['2'], {'a': 4, 'b': [6, 'x']}),
    ]:
        con.execute_command('JSON.SET', 'doc', '$', json.dumps(doc))
        with con.pipeline(transaction=True) as pipe:
            pipe.execute_command('JSON.PATH', 'doc', '$..*')
            pipe.execute_command('JSON.TYPE', 'doc', '$..*')
            pipe.execute_command(command, 'doc', '$..*', *args)
            locations, before, reply = pipe.execute()
        locations, results = json.loads(locations), _slots(command, reply)
        env.assertEqual(len(locations), len(before), message=command)
        env.assertEqual(len(locations), len(results), message=command)
        for location, kind, result in zip(locations, before, results):
            env.assertEqual(result is None, kind not in types, message='%s %s %s' % (command, location, result))
        env.assertEqual(json.loads(con.execute_command('JSON.GET', 'doc', '$')), [after], message=command)

    # Member order that differs from insertion order is the same for JSON.PATH and the write that follows it.
    con.execute_command('JSON.SET', 'doc', '$', '{"c":[1,2,3],"b":[1,2,3,4],"a":[1,2,3,4,5]}')
    con.execute_command('JSON.DEL', 'doc', '$.c')
    con.execute_command('JSON.SET', 'doc', '$.c', '[1,2,3]')
    with con.pipeline(transaction=True) as pipe:
        pipe.execute_command('JSON.PATH', 'doc', '$.*')
        pipe.execute_command('JSON.ARRTRIM', 'doc', '$.*', 0, -2)
        locations, lengths = pipe.execute()
    locations = json.loads(locations)
    env.assertEqual(locations, ["$['%s']" % name for name in con.execute_command('JSON.OBJKEYS', 'doc', '$')[0]])
    for location, length in zip(locations, lengths):
        env.assertEqual(con.execute_command('JSON.ARRLEN', 'doc', location), [length], message=location)

    # JSON.DEBUG MEMORY reports one size per path.
    con.execute_command('JSON.SET', 'doc', '$', json.dumps(DOCS['items']))
    locations = json.loads(con.execute_command('JSON.PATH', 'doc', '$..*'))
    sizes = con.execute_command('JSON.DEBUG', 'MEMORY', 'doc', '$..*')
    env.assertEqual(len(locations), len(sizes))
    for location, size in zip(locations, sizes):
        env.assertEqual(con.execute_command('JSON.DEBUG', 'MEMORY', 'doc', location), [size], message=location)


PATH_LIB = """#!lua name=json_path_test
redis.register_function{function_name='path_ro', flags={'no-writes'},
    callback=function(keys, args) return redis.call('JSON.PATH', keys[1], unpack(args)) end}
"""
PATH_SCRIPT = "return redis.call('JSON.PATH', KEYS[1], unpack(ARGV))"


def test_json_path_in_scripts():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    con.execute_command('JSON.SET', 'doc', '$', '{"a":[1,2,null]}')
    con.execute_command('FUNCTION', 'LOAD', 'REPLACE', PATH_LIB)
    try:
        for key, args in [('doc', ('$.a[*]',)), ('doc', ('$.a[*]', '$.none')), ('doc', ()), ('missing', ('$',))]:
            # The key order of a several-path reply is not fixed, so compare decoded replies.
            def path_from(*command):
                reply = con.execute_command(*command)
                return reply if reply is None else json.loads(reply)
            expected = path_from('JSON.PATH', key, *args)
            for command in [('EVAL', PATH_SCRIPT), ('EVAL_RO', PATH_SCRIPT), ('FCALL_RO', 'path_ro')]:
                env.assertEqual(path_from(*command, 1, key, *args), expected, message='%s %s %r' % (command[0], key, args))
    finally:
        con.execute_command('FUNCTION', 'DELETE', 'json_path_test')

    # What Lua receives: a string, a table of tables with RESP3 FORMAT EXPAND, and false or nil for a missing key.
    for resp, key, args, expected in [(2, 'doc', "'$.a[*]'", 'string'), (2, 'missing', "'$'", 'boolean'),
                                      (3, 'doc', "'$.a[*]'", 'string'), (3, 'missing', "'$'", 'nil'),
                                      (3, 'doc', "'FORMAT', 'EXPAND', '$.a[*]'", 'table'),
                                      (3, 'missing', "'FORMAT', 'EXPAND', '$'", 'nil')]:
        script = "redis.setresp(%d); return type(redis.call('JSON.PATH', KEYS[1], %s))" % (resp, args)
        env.expect('EVAL', script, 1, key).equal(expected)
    script = "redis.setresp(3); local r = redis.call('JSON.PATH', KEYS[1], 'FORMAT', 'EXPAND', '$.a[0]', '$.a[1]'); return {r[1][1], r[2][1]}"
    env.expect('EVAL', script, 1, 'doc').equal(["$['a'][0]", "$['a'][1]"])


def test_json_path_client_tracking():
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
        env.assertEqual(tracked.execute_command('JSON.PATH', 'doc', '$.a'), '["$[\'a\']"]')
        # The missing key is tracked too, so a client caching the null hears when the key appears.
        env.assertEqual(tracked.execute_command('JSON.PATH', 'missing', '$'), None)
        for key in ['untracked', 'doc', 'missing']:
            con.execute_command('JSON.SET', key, '$', '1')
        for key in ['doc', 'missing']:
            msg = sub.get_message(timeout=1)
            env.assertEqual(msg and msg['data'], [key])
        env.assertIsNone(sub.get_message(timeout=0.2))
    finally:
        tracked.close()
        sub.close()


def test_json_path_order_survives_reload():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    # Deletes and merges leave the members out of insertion order.
    con.execute_command('JSON.SET', 'doc', '$', json.dumps(DOC))
    con.execute_command('JSON.DEL', 'doc', '$.a')
    con.execute_command('JSON.SET', 'doc', '$.a', '1')
    con.execute_command('JSON.MERGE', 'doc', '$', '{"str":null,"added":{"x":[1,{"y":2}]}}')
    con.execute_command('JSON.DEL', 'doc', '$.obj.k[0]')
    expected = con.execute_command('JSON.PATH', 'doc', '$..*')
    reloads = [('DEBUG', 'RELOAD')] + ([('DEBUG', 'LOADAOF')] if env.useAof else [])
    for reload in reloads:
        con.execute_command(*reload)
        env.assertEqual(con.execute_command('JSON.PATH', 'doc', '$..*'), expected, message=' '.join(reload))


def _assert_paths(env, key, path, expected):
    message = '%s %s' % (key, path[:60])
    env.assertEqual(json.loads(env.cmd('JSON.PATH', key, path)), expected, message=message)
    values = json.loads(env.cmd('JSON.GET', key, path))
    env.assertEqual(len(values), len(expected), message=message)
    for location, value in zip(expected, values):
        env.assertEqual(json.loads(env.cmd('JSON.GET', key, location)), [value], message=message + ' ' + location[-40:])


def test_json_path_deep_documents():
    env = Env(decodeResponses=True)
    # 127 nesting levels: the deepest document JSON.SET accepts.
    depth = 127
    env.expect('JSON.SET', 'deep_arr', '$', '[' * depth + '1' + ']' * depth).ok()
    env.expect('JSON.SET', 'deep_obj', '$', '{"a":' * (depth - 1) + '{"leaf":1}' + '}' * (depth - 1)).ok()
    arr_levels = ['$' + '[0]' * i for i in range(1, depth + 1)]
    obj_levels = ['$' + "['a']" * i for i in range(1, depth)] + ['$' + "['a']" * (depth - 1) + "['leaf']"]
    leaf_arr, leaf_obj = arr_levels[-1], obj_levels[-1]
    for key, path, expected in [
        ('deep_arr', leaf_arr, [leaf_arr]), ('deep_arr', '$' + '[-1]' * depth, [leaf_arr]),
        ('deep_arr', '$' + '[*]' * depth, [leaf_arr]), ('deep_arr', '$' + '[*]' * (depth + 1), []),
        ('deep_arr', '$..[?(@ == 1)]', [leaf_arr]), ('deep_arr', '$..*', arr_levels),
        ('deep_obj', '$' + '.a' * (depth - 1) + '.leaf', [leaf_obj]), ('deep_obj', leaf_obj, [leaf_obj]),
        ('deep_obj', '$' + '.*' * depth, [leaf_obj]), ('deep_obj', '$' + '.*' * (depth + 1), []),
        ('deep_obj', '$..leaf', [leaf_obj]), ('deep_obj', '$..a', obj_levels[:-1]),
        ('deep_obj', '$..[?(@.leaf == 1)]', [obj_levels[-2]]), ('deep_obj', '$..*', obj_levels),
    ]:
        _assert_paths(env, key, path, expected)


def test_json_path_wide_documents():
    env = Env(decodeResponses=True)
    n = 20000
    env.expect('JSON.SET', 'wide', '$', json.dumps({'arr': list(range(n)), 'obj': {'k%d' % i: i for i in range(n)}})).ok()
    arr = ["$['arr'][%d]" % i for i in range(n)]
    obj = ["$['obj']['k%d']" % i for i in range(n)]
    last = n - 1
    # Every match in document order: 20k elements, 20k members, then all 40k (a 750 KB reply).
    for path, expected in [('$.arr[*]', arr), ('$.obj.*', obj), ('$..*', ["$['arr']", "$['obj']"] + arr + obj)]:
        env.assertEqual(json.loads(env.cmd('JSON.PATH', 'wide', path)), expected, message=path)
        env.assertEqual(len(json.loads(env.cmd('JSON.GET', 'wide', path))), len(expected), message=path)
    # Boundary indexes, slices, and filters matching the first or last element or none.
    for path, expected in [
        ('$.arr[%d]' % last, arr[-1:]), ('$.arr[%d]' % n, []), ('$.arr[-%d]' % n, arr[:1]),
        ('$.arr[%d:]' % last, arr[-1:]), ('$.arr[%d:]' % n, []), ('$.arr[0:%d:%d]' % (n, last), [arr[0], arr[-1]]),
        ('$.arr[?(@ == 0)]', arr[:1]), ('$.arr[?(@ == %d)]' % last, arr[-1:]), ('$.arr[?(@ < 0)]', []),
        ('$.obj.k%d' % last, obj[-1:]), ('$.obj.k%d' % n, []),
        ('$.obj[?(@ == 0)]', obj[:1]), ('$.obj[?(@ == %d)]' % last, obj[-1:]), ('$.obj[?(@ < 0)]', []),
        ('$..k%d' % last, obj[-1:]), ('$..nothing', []),
    ]:
        _assert_paths(env, 'wide', path, expected)


# Member names for the random documents: dots, quotes, a backslash, inner and trailing
# spaces, non-ASCII, `$`, digits, `*` and the empty name. Names with a leading space or a
# control character are left out: the path parser drops the space and does not decode
# control-character escapes (see test_json_path_normalized_names).
FUZZ_NAMES = ['a', 'b', 'price', 'a.b', "it's", 'dq"', 'back\\slash', 'sp ace', 'trail ', 'שלום', '$', '0', '', '*']
FUZZ_STRINGS = ['', 'a', 'b', 'price']
FUZZ_LITERALS = [-1, 0, 1, 3, 'a', 'price', None, True]
IDENTIFIER = re.compile(r'[A-Za-z_][A-Za-z0-9_]*')
_MISSING = object()


def _random_value(rng, depth):
    kind = rng.choice(['int', 'str', 'bool', 'null'] + ['arr', 'obj'] * 2 * (depth > 0))
    if kind == 'int':
        return rng.randint(-2, 5)
    if kind == 'str':
        return rng.choice(FUZZ_STRINGS)
    if kind == 'bool':
        return rng.random() < 0.5
    if kind == 'null':
        return None
    if kind == 'arr':
        return [_random_value(rng, depth - 1) for _ in range(rng.randint(0, 4))]
    return {name: _random_value(rng, depth - 1) for name in rng.sample(FUZZ_NAMES, rng.randint(0, 4))}


def _escape(name, quote):
    return name.replace('\\', '\\\\').replace(quote, '\\' + quote)


def _quoted(rng, name):
    quote = rng.choice(["'", '"'])
    return quote + _escape(name, quote) + quote


def _random_selector(rng, descendant, node):
    """Returns (path text, selector) for one segment, mostly naming members or indexes of `node`."""
    children = _children(node)
    def name():
        names = [key for key, _ in children if isinstance(node, dict)]
        return rng.choice(names) if names and rng.random() < 0.8 else rng.choice(FUZZ_NAMES)
    def index():
        size = len(children) if isinstance(node, list) else 0
        return rng.randint(-size, size - 1) if size and rng.random() < 0.8 else rng.randint(-5, 5)
    def member(name):
        return ('.' + name) if IDENTIFIER.fullmatch(name) and rng.random() < 0.5 else '[%s]' % _quoted(rng, name)
    # Mostly selectors that suit `node`, sometimes ones that cannot match it.
    kinds = ['name', 'names'] * (2 if isinstance(node, dict) else 1) + ['index', 'indexes', 'slice'] * (
        2 if isinstance(node, list) else 1)
    kind = rng.choice(kinds + ['wild', 'filter'] * 2)
    if kind == 'name':
        selected = name()
        text = member(selected)
        return (text[1:] if descendant and text[0] == '.' else text), ('names', [selected])
    if kind == 'names':
        names = [name() for _ in range(rng.randint(2, 3))]
        return '[%s]' % ','.join(_quoted(rng, selected) for selected in names), ('names', names)
    if kind == 'wild':
        return rng.choice(['*' if descendant else '.*', '[*]']), ('wild',)
    if kind in ('index', 'indexes'):
        indexes = [index() for _ in range(1 if kind == 'index' else rng.randint(2, 3))]
        return '[%s]' % ','.join(map(str, indexes)), ('indexes', indexes)
    if kind == 'slice':
        start, end = [rng.choice([None, index()]) for _ in range(2)]
        step = rng.choice([None, 1, 2, 3])
        text = '%s:%s' % ('' if start is None else start, '' if end is None else end)
        return '[%s]' % (text if step is None else '%s:%d' % (text, step)), ('slice', start, end, step)
    # A filter on `@` or on one member of `@`, compared with a value that some children hold.
    fields = [key for _, child in children if isinstance(child, dict) for key in child] + [None]
    field = rng.choice(fields) if rng.random() < 0.7 else rng.choice([None, 'a', 'price'])
    operands = [_operand(child, field) for _, child in children]
    scalars = [value for value in operands if value is None or isinstance(value, (bool, int, str))]
    value = rng.choice(scalars) if scalars and rng.random() < 0.6 else rng.choice(FUZZ_LITERALS)
    literal = _quoted(rng, value) if isinstance(value, str) else json.dumps(value)
    op = rng.choice(['==', '!=', '<', '<=', '>', '>='])
    test = '@%s %s %s' % ('' if field is None else member(field), op, literal)
    return '[?(%s)]' % test, ('filter', field, op, value)


def _random_path(rng, doc):
    """Returns (path text, [(descendant, selector)]), with at most one `..` segment. Segments
    follow one existing location most of the time, so most paths match something."""
    text, segments, descended, node = '$', [], False, doc
    for _ in range(rng.randint(1, 4)):
        if segments and not _children(node) and rng.random() < 0.8:
            break
        descendant = not descended and rng.random() < 0.25
        descended |= descendant
        if descendant:
            containers = [visited for _, visited in _visit((), node) if _children(visited)]
            node = rng.choice(containers) if containers else node
        selector_text, selector = _random_selector(rng, descendant, node)
        text += ('..' if descendant else '') + selector_text
        segments.append((descendant, selector))
        matched = _select(node, selector)
        node = rng.choice(matched)[1] if matched else None
    return text, segments


def _children(node):
    if isinstance(node, list):
        return list(enumerate(node))
    if isinstance(node, dict):
        return list(node.items())
    return []


def _operand(child, field):
    if field is None:
        return child
    return child.get(field, _MISSING) if isinstance(child, dict) else _MISSING


def _compare(left, op, right):
    # As in RFC 9535 2.3.5.2.2, != negates == and an ordering needs two values of one type.
    # Unlike the RFC, RedisJSON also orders booleans, false before true.
    equal = left is not _MISSING and type(left) == type(right) and left == right
    if op in ('==', '!='):
        return equal == (op == '==')
    if type(left) != type(right) or type(left) not in (int, str, bool):
        return op in ('<=', '>=') and equal
    return {'<': left < right, '<=': left <= right, '>': left > right, '>=': left >= right}[op]


def _select(node, selector):
    kind = selector[0]
    if kind == 'names':
        return [(name, node[name]) for name in selector[1] if isinstance(node, dict) and name in node]
    if kind == 'wild':
        return _children(node)
    if kind == 'filter':
        _, field, op, value = selector
        return [(key, child) for key, child in _children(node) if _compare(_operand(child, field), op, value)]
    if not isinstance(node, list):
        return []
    if kind == 'indexes':
        # A negative index before the start selects element 0, as in JSON.GET.
        indexes = [i if i >= 0 else max(len(node) + i, 0) for i in selector[1]]
        return [(i, node[i]) for i in indexes if i < len(node)]
    _, start, end, step = selector
    return [(i, node[i]) for i in range(len(node))[start:end:step]]


def _visit(location, node):
    yield location, node
    for key, child in _children(node):
        yield from _visit(location + (key,), child)


def _evaluate(doc, segments):
    """Reference evaluator for the generated paths: [(location, value)] in match order."""
    nodes = [((), doc)]
    for descendant, selector in segments:
        nodes = [(location + (key,), child)
                 for start in nodes
                 for location, visited in (_visit(*start) if descendant else [start])
                 for key, child in _select(visited, selector)]
    return nodes


def _normalized(location):
    return '$' + ''.join('[%d]' % key if isinstance(key, int) else "['%s']" % _escape(key, "'") for key in location)


def test_json_path_random_paths():
    # Seeded random documents and paths, checked against _evaluate, JSON.GET and JSON.EXIST.
    env = Env(decodeResponses=True)
    for seed in range(200):
        rng = random.Random(seed)
        doc = None
        while len(list(_visit((), doc))) < 6:
            doc = _random_value(rng, 4)
        env.expect('JSON.SET', 'fuzz', '$', json.dumps(doc)).ok()
        queries, texts = {}, []
        for _ in range(10):
            text, segments = _random_path(rng, doc)
            matches = _evaluate(doc, segments)
            paths = [_normalized(location) for location, _ in matches]
            message = 'seed %d: %s on %s' % (seed, text, json.dumps(doc))
            env.assertEqual(json.loads(env.cmd('JSON.PATH', 'fuzz', text)), paths, message=message)
            env.assertEqual(json.loads(env.cmd('JSON.GET', 'fuzz', text)), [value for _, value in matches], message=message)
            env.assertEqual(env.cmd('JSON.EXIST', 'fuzz', text), int(bool(matches)), message=message)
            # Each returned path selects exactly the match it names.
            for path, (_, value) in list(zip(paths, matches))[:5]:
                env.assertEqual(json.loads(env.cmd('JSON.PATH', 'fuzz', path)), [path], message=message + ' ' + path)
                env.assertEqual(json.loads(env.cmd('JSON.GET', 'fuzz', path)), [value], message=message + ' ' + path)
            queries[text] = paths
            texts.append(text)
        # Several paths in one call reply with an object keyed by path, repeats merged.
        env.assertEqual(json.loads(env.cmd('JSON.PATH', 'fuzz', *texts)), queries, message='seed %d' % seed)
