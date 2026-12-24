import json
from RLTest import Env


SRC = '{copy}:source'
DST = '{copy}:destination'


def put(env, key, value):
    env.expect('JSON.SET', key, '$', json.dumps(value)).ok()


def get(env, key):
    return json.loads(env.cmd('JSON.GET', key))


def copy_response(env, pairs):
    """Expected wire shape: RESP3 map, RESP2 alternating paths and values."""
    if env.protocol == 3:
        return dict(pairs)
    return [item for pair in pairs for item in pair]


def copy_rows(env, reply):
    # Assert the protocol shape before normalizing for document-content checks.
    if env.protocol == 3:
        env.assertTrue(isinstance(reply, dict))
        return list(reply.items())
    env.assertTrue(isinstance(reply, list))
    env.assertEqual(len(reply) % 2, 0)
    env.assertTrue(all(isinstance(path, str) for path in reply[::2]))
    return list(zip(reply[::2], reply[1::2]))


def expect_copy(env, source, source_path, destination, destination_path, *options):
    expected = json.loads(env.cmd('JSON.GET', source, source_path))[0]
    reply = copy_rows(env, env.cmd('JSON.COPY', source, source_path, destination, destination_path, *options))
    env.assertEqual(len(reply), 1)
    env.assertEqual(reply[0][0], json.loads(env.cmd('JSON.PATH', destination, destination_path))[0])
    env.assertEqual(json.loads(reply[0][1]), expected)


def test_json_copy_values_and_conditions():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        for value in [None, False, 0, 'hello', {}, [], {'city': 'Haifa'}, [1, 2]]:
            put(env, SRC, {'value': value})
            put(env, DST, {'keep': 1, 'target': {}})
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.target', 'NX').equal(copy_response(env, []))
            env.assertEqual(get(env, DST), {'keep': 1, 'target': {}})
            expect_copy(env, SRC, '$.value', DST, '$.target', 'XX')
            env.assertEqual(get(env, DST), {'keep': 1, 'target': value})
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.missing', 'XX').equal(copy_response(env, []))
            expect_copy(env, SRC, '$.value', DST, '$.missing', 'nx')
            env.assertEqual(get(env, SRC), {'value': value})
            env.assertEqual(get(env, DST)['missing'], value)
        env.expect('JSON.SET', SRC, '$.value[0]', '99').ok()
        env.assertEqual(get(env, DST)['target'], [1, 2])


def test_json_copy_same_key_and_overlap():
    env = Env(decodeResponses=True)
    put(env, SRC, {'a': {'x': 1}})
    expect_copy(env, SRC, '$.a', SRC, '$.a.backup')
    env.assertEqual(get(env, SRC), {'a': {'x': 1, 'backup': {'x': 1}}})
    expect_copy(env, SRC, '$.a.backup', SRC, '$')
    env.assertEqual(get(env, SRC), {'x': 1})
    env.expect('JSON.COPY', SRC, '$.x', SRC, "$['x']", 'XX').equal(copy_response(env, []))
    env.expect('JSON.COPY', SRC, '$.x', SRC, '.x', 'NX').equal(copy_response(env, []))
    env.assertEqual(get(env, SRC), {'x': 1})


def test_json_copy_array_elements_and_literal_keys():
    env = Env(decodeResponses=True)
    put(env, SRC, {'values': [10, 20, 30], '*': {'city': 'Haifa'}})
    put(env, DST, {'items': [1, 2, 3]})
    expect_copy(env, SRC, '$.values[-1]', DST, '$.items[0]')
    env.assertEqual(get(env, DST), {'items': [30, 2, 3]})
    expect_copy(env, SRC, "$['*']", DST, '$.items[1]')
    env.assertEqual(get(env, DST), {'items': [30, {'city': 'Haifa'}, 3]})
    before = get(env, DST)
    env.expect('JSON.COPY', SRC, '$', DST, '$.items[9]').raiseError().contains('index out of range')
    env.assertEqual(get(env, DST), before)


def test_json_copy_validates_new_destination():
    env = Env(decodeResponses=True, moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"type":"object","required":["profile"],"properties":{"profile":{"properties":{"age":{"minimum":18}}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, DST).ok()
    put(env, SRC, {'age': 17})
    env.expect('JSON.COPY', SRC, '$', DST, '$', 'XX').equal(copy_response(env, []))
    env.expect('JSON.COPY', SRC, '$', DST, '$').error().contains("Schema 'adult'")
    env.expect('JSON.COPY', SRC, '$.age', DST, '$.profile.age', 'NX').error().contains("$['profile']['age']")
    env.expect('EXISTS', DST).equal(0)
    env.assertEqual(get(env, SRC), {'age': 17})
    put(env, SRC, {'age': 18})
    expect_copy(env, SRC, '$.age', DST, '$.profile.age', 'NX')
    env.assertEqual(get(env, DST), {'profile': {'age': 18}})


def test_json_copy_validates_root_replacement():
    env = Env(decodeResponses=True)
    put(env, DST, {'old': 1})
    put(env, SRC, {'profile': {'age': 17}})
    schema = '{"required":["age"],"properties":{"age":{"minimum":18}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, DST).ok()
    # A skipped copy must not validate the existing document or the source.
    env.expect('JSON.COPY', DST, '$', DST, '$').equal(copy_response(env, []))
    env.expect('JSON.COPY', SRC, '$.profile', DST, '$', 'NX').equal(copy_response(env, []))
    env.expect('EXPIRE', DST, 600).true()
    expiry = env.cmd('PEXPIRETIME', DST)
    env.expect('JSON.COPY', SRC, '$.profile', DST, '.', 'XX').error().contains("$['age']")
    env.assertEqual(get(env, DST), {'old': 1})
    env.expect('PEXPIRETIME', DST).equal(expiry)
    put(env, SRC, {'profile': {'age': 18}})
    expect_copy(env, SRC, '$.profile', DST, '$', 'XX')
    env.assertEqual(get(env, DST), {'age': 18})


def test_json_copy_validates_existing_fields():
    env = Env(decodeResponses=True)
    put(env, SRC, {'age': 17})
    put(env, DST, {'age': 16, 'n': 1})
    strict = DST + ':strict'
    put(env, strict, {'age': 17, 'n': 1})
    schema = '{"properties":{"age":{"minimum":18}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, DST).ok()
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, strict, 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.COPY', SRC, '$.age', DST, '$.age', 'NX').equal(copy_response(env, []))
    env.expect('JSON.COPY', SRC, '$.age', DST, '.age', 'XX').error().contains("$['age']")
    env.assertEqual(get(env, DST), {'age': 16, 'n': 1})
    env.expect('JSON.COPY', SRC, '$.age', strict, '$.n').error().contains("$['age']")
    env.assertEqual(get(env, strict), {'age': 17, 'n': 1})
    expect_copy(env, SRC, '$.age', DST, '$.n')


def test_json_copy_validates_all_replacements_together():
    env = Env(decodeResponses=True)
    put(env, DST, {'a': 1, 'b': 1, 'src': 2})
    schema = '{"if":{"properties":{"a":{"const":2}}},"then":{"properties":{"b":{"const":2}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'pair', schema, 'PREFIX', 1, DST).ok()
    env.expect('JSON.COPY', DST, '$.src', DST, '$.a').error().contains("Schema 'pair'")
    env.assertEqual(get(env, DST), {'a': 1, 'b': 1, 'src': 2})
    rows = copy_rows(env, env.cmd('JSON.COPY', DST, '$.src', DST, '$["b","a","src","b"]'))
    env.assertEqual(rows, [("$['b']", '2'), ("$['a']", '2')])
    env.assertEqual(get(env, DST), {'a': 2, 'b': 2, 'src': 2})


def test_json_copy_validates_insertions():
    for auto in ('no', 'yes'):
        env = Env(decodeResponses=True, moduleArgs=f'json-auto-create-deep-paths {auto}', noDefaultModuleArgs=True)
        schema = '{"properties":{"age":{"minimum":18}},"maxProperties":2}'
        env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, DST).ok()
        put(env, DST, {'name': 'Tal'})
        put(env, SRC, 17)
        env.expect('JSON.COPY', SRC, '$', DST, '$.age', 'XX').equal(copy_response(env, []))
        env.expect('JSON.COPY', SRC, '$', DST, '$.age', 'NX').error().contains("$['age']")
        env.assertEqual(get(env, DST), {'name': 'Tal'})
        put(env, SRC, 18)
        expect_copy(env, SRC, '$', DST, '$.age', 'NX')
        put(env, SRC, 17)
        env.expect('JSON.COPY', SRC, '$', DST, '$.age', 'NX').equal(copy_response(env, []))
        env.expect('JSON.COPY', SRC, '$', DST, '$.extra').error().contains('maxProperties')
        env.assertEqual(get(env, DST), {'name': 'Tal', 'age': 18})


def test_json_copy_validates_deep_insertions_together():
    env = Env(decodeResponses=True, moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"items":{"properties":{"profile":{"properties":{"age":{"minimum":18}}}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, DST, 'POLICY', 'ALWAYS').ok()
    put(env, DST, [{}, {}])
    put(env, SRC, 17)
    path = '$[1,0,1].profile.age'
    env.expect('JSON.COPY', SRC, '$', DST, path).error().contains("Schema 'adult'")
    env.assertEqual(get(env, DST), [{}, {}])
    put(env, SRC, 18)
    env.expect('JSON.COPY', SRC, '$', DST, path).equal(copy_response(env, [
        ["$[1]['profile']['age']", '18'], ["$[0]['profile']['age']", '18']]))
    env.assertEqual(get(env, DST), [{'profile': {'age': 18}}, {'profile': {'age': 18}}])


def test_json_copy_validates_mixed_changes_together():
    env = Env(decodeResponses=True, moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    # Replacing a.age with 2 requires inserting b.age in the same write.
    schema = {
        'if': {'properties': {'a': {'properties': {'age': {'const': 2}}}}},
        'then': {'properties': {'b': {'required': ['age']}}},
        'properties': {'b': {'properties': {'age': {'maximum': 2}}}},
    }
    for policy in ('MODIFIED_ONLY', 'ALWAYS'):
        key = DST + policy
        env.expect('JSON.SCHEMA.CREATE', policy, json.dumps(schema), 'PREFIX', 1, key, 'POLICY', policy).ok()
        before = {'a': {'age': 1}, 'b': {}}
        put(env, key, before)
        path = "$['b','a','b'].age"
        put(env, SRC, 3)
        env.expect('JSON.COPY', SRC, '$', key, path).error().contains("$['b']['age']")
        env.assertEqual(get(env, key), before)
        put(env, SRC, 2)
        env.expect('JSON.COPY', SRC, '$', key, path, 'XX').error().contains("Schema")
        env.assertEqual(get(env, key), before)
        env.expect('JSON.COPY', SRC, '$', key, path).equal(copy_response(env, [
            ["$['b']['age']", '2'], ["$['a']['age']", '2']]))
        env.assertEqual(get(env, key), {'a': {'age': 2}, 'b': {'age': 2}})


def test_json_copy_creation_and_ttl():
    env = Env(decodeResponses=True)
    put(env, SRC, {'value': 42})
    env.cmd('PEXPIRE', SRC, 60000)
    env.expect('JSON.COPY', SRC, '$', DST, '$', 'XX').equal(copy_response(env, []))
    env.expect('EXISTS', DST).equal(0)
    expect_copy(env, SRC, '$', DST, '$', 'NX')
    env.expect('PTTL', DST).equal(-1)
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    try:
        for auto_create in ['no', 'yes']:
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', auto_create)
            for path in ['$', '.']:
                env.expect('JSON.COPY', SRC, '$', DST, path, 'NX').equal(copy_response(env, []))
            env.assertEqual(get(env, DST), {'value': 42})
        env.cmd('PEXPIRE', DST, 60000)
        deadline = env.cmd('PEXPIRETIME', DST)
        expect_copy(env, SRC, '$.value', DST, '$')
        env.expect('PEXPIRETIME', DST).equal(deadline)
        env.assertEqual(get(env, DST), 42)
        put(env, DST, {})
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'no')
        env.expect('JSON.COPY', SRC, '$.value', DST, '$.a.b').equal(copy_response(env, []))
        env.assertEqual(get(env, DST), {})
        env.cmd('DEL', DST)
        env.expect('JSON.COPY', SRC, '$.value', DST, '$.a.b').raiseError().contains('root')
        env.expect('EXISTS', DST).equal(0)
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
        expect_copy(env, SRC, '$.value', DST, '$.a.b')
        env.assertEqual(get(env, DST), {'a': {'b': 42}})
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_errors_leave_destination_unchanged():
    env = Env(decodeResponses=True)
    put(env, SRC, {'value': None})
    put(env, DST, {'target': 'keep'})
    env.cmd('PEXPIRE', DST, 60000)
    deadline = env.cmd('PEXPIRETIME', DST)
    env.expect('JSON.COPY', '{copy}:absent', '$', DST, '$.target').raiseError().contains('source key')
    env.expect('JSON.COPY', SRC, '$.missing', DST, '$.target', 'NX').raiseError().contains('source path')
    for path in ['$.value + 1', '$[']:
        env.expect('JSON.COPY', SRC, '$.value', DST, path).raiseError()
    env.expect('JSON.COPY', SRC, '$[', DST, '$').raiseError()
    env.expect('JSON.COPY', SRC, '$', DST).raiseError()
    for options in [('NX', 'XX'), ('NX', 'NX'), ('REPLACE',)]:
        env.expect('JSON.COPY', SRC, '$', DST, '$', *options).raiseError().contains('syntax')
    env.cmd('SET', '{copy}:plain', 'text')
    env.expect('JSON.COPY', '{copy}:plain', '$', DST, '$').raiseError().contains('wrong Redis type')
    env.expect('JSON.COPY', SRC, '$', '{copy}:plain', '$').raiseError().contains('wrong Redis type')
    env.expect('GET', '{copy}:plain').equal('text')
    env.assertEqual(get(env, DST), {'target': 'keep'})
    env.expect('PEXPIRETIME', DST).equal(deadline)


def test_json_copy_key_specs():
    env = Env(decodeResponses=True)
    env.expect('COMMAND GETKEYS', 'JSON.COPY', SRC, '$', DST, '$', 'NX').equal([SRC, DST])


def test_json_copy_depth_failure_preserves_destination():
    env = Env(decodeResponses=True)
    value = 1
    for _ in range(100):
        value = {'a': value}
    put(env, SRC, value)
    target = 0
    for _ in range(30):
        target = {'b': target}
    put(env, DST, target)
    env.cmd('PEXPIRE', DST, 60000)
    deadline = env.cmd('PEXPIRETIME', DST)
    env.expect('JSON.COPY', SRC, '$', DST, '$' + '.b' * 30).raiseError().contains('recursion limit')
    env.assertEqual(get(env, DST), target)
    env.expect('PEXPIRETIME', DST).equal(deadline)
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    try:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
        env.expect('JSON.COPY', SRC, '$', DST, '$' + '.missing' * 30).raiseError().contains('recursion limit')
        env.assertEqual(get(env, DST), target)
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_emits_only_copy_event_on_destination():
    env = Env(decodeResponses=True)
    put(env, SRC, {'value': 1})
    put(env, DST, {'target': 0})
    old_events = env.cmd('CONFIG', 'GET', 'notify-keyspace-events')[1]
    try:
        env.cmd('CONFIG', 'SET', 'notify-keyspace-events', 'KEd')
        with env.getConnection().pubsub() as events:
            events.subscribe('__keyevent@0__:json.copy', '__keyevent@0__:json.set')
            for _ in range(2):
                events.get_message(timeout=1)
            expect_copy(env, SRC, '$.value', DST, '$.target')
            message = events.get_message(timeout=1)
            env.assertTrue(message is not None)
            env.assertEqual(message['channel'], '__keyevent@0__:json.copy')
            env.assertEqual(message['data'], DST)
            env.assertEqual(events.get_message(timeout=0.1), None)
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.target', 'NX').equal(copy_response(env, []))
            env.expect('JSON.COPY', SRC, '$.missing', DST, '$.target').raiseError()
            env.assertEqual(events.get_message(timeout=0.1), None)
    finally:
        env.cmd('CONFIG', 'SET', 'notify-keyspace-events', old_events)


def test_json_copy_source_queries():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        put(env, SRC, {'users': [{'id': 42, 'value': {'city': 'Haifa'}},
                                {'id': 43, 'value': {'city': 'Paris'}}]})
        put(env, DST, {'target': 'keep'})
        for path in ['$.users[?(@.id == 42)].value', '$.users[0:1].value',
                     '$.users[0].value.*', '$..users[?(@.id == 42)].value']:
            expect_copy(env, SRC, path, DST, '$.target')
            expected = 'Haifa' if path.endswith('.*') else {'city': 'Haifa'}
            env.assertEqual(get(env, DST), {'target': expected})
        # A whole container is one match, regardless of its number of elements.
        expect_copy(env, SRC, '$.users', DST, '$.target')
        env.assertEqual(get(env, DST)['target'], get(env, SRC)['users'])
        # A query source is captured before an overlapping destination replaces it.
        expect_copy(env, SRC, '$.users[?(@.id == 42)].value', SRC, '$')
        env.assertEqual(get(env, SRC), {'city': 'Haifa'})
        for value in [None, False, 0, '', [], {}]:
            put(env, SRC, {'value': value})
            expect_copy(env, SRC, '$.*', DST, '$.target')
            env.assertEqual(get(env, DST), {'target': value})


def test_json_copy_source_query_errors_before_writing():
    env = Env(decodeResponses=True)
    put(env, SRC, {'items': [1, 2, 3]})
    put(env, DST, {'target': 'keep'})
    env.cmd('PEXPIRE', DST, 60000)
    deadline = env.cmd('PEXPIRETIME', DST)
    for path, error in [
        ('$.items[?(@ > 9)]', 'source path does not exist'),
        ('$.items[*]', 'source path must match exactly one value'),
        ('$.items[0:2]', 'source path must match exactly one value'),
        ('$.items[0,0]', 'source path must match exactly one value'),
        ('$.items[0] + 1', 'projection'),
    ]:
        for option in [[], ['NX'], ['XX']]:
            env.expect('JSON.COPY', SRC, path, DST, '$.target', *option).raiseError().contains(error)
            env.assertEqual(get(env, DST), {'target': 'keep'})
            env.expect('PEXPIRETIME', DST).equal(deadline)
            env.expect('JSON.COPY', SRC, path, '{copy}:absent', '$', *option).raiseError().contains(error)
            env.expect('EXISTS', '{copy}:absent').equal(0)
        env.expect('JSON.COPY', SRC, path, SRC, '$').raiseError().contains(error)
        env.assertEqual(get(env, SRC), {'items': [1, 2, 3]})


def test_json_copy_multiple_destinations_and_paths():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        put(env, SRC, {'value': {'city': 'Haifa'}})
        initial = {'items': [{'active': True, 'v': 0}, {'active': False, 'v': 1},
                             {'active': True, 'v': 2}], '0': {'v': 3}}
        for path in ['$.items[*].v', '$.items[0:2].v',
                     '$.items[?(@.active == true)].v', '$..v', '$.items[0,0,2].v']:
            put(env, DST, initial)
            expected_paths = list(dict.fromkeys(json.loads(env.cmd('JSON.PATH', DST, path))))
            reply = copy_rows(env, env.cmd('JSON.COPY', SRC, '$.value', DST, path))
            env.assertEqual(len(reply), len(expected_paths))
            if protocol == 3:
                env.assertEqual({row[0] for row in reply}, set(expected_paths))
            else:
                env.assertEqual([row[0] for row in reply], expected_paths)
            for target, value in reply:
                env.assertEqual(json.loads(value), {'city': 'Haifa'})
                env.assertEqual(json.loads(env.cmd('JSON.GET', DST, target)), [{'city': 'Haifa'}])
        special = "a'\\\n"
        put(env, DST, {special: 1, '0': 2})
        expected_paths = json.loads(env.cmd('JSON.PATH', DST, '$.*'))
        reply = copy_rows(env, env.cmd('JSON.COPY', SRC, '$.value', DST, '$.*'))
        if protocol == 3:
            env.assertEqual({row[0] for row in reply}, set(expected_paths))
        else:
            env.assertEqual([row[0] for row in reply], expected_paths)


def test_json_copy_multi_conditions_and_overlaps():
    env = Env(decodeResponses=True)
    put(env, SRC, {'value': None})
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    try:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
        put(env, DST, {'items': [{'v': 1}, {}]})
        env.expect('JSON.COPY', SRC, '$.value', DST, '$.items[*].v', 'NX').equal(copy_response(env, [
            ["$['items'][1]['v']", 'null']]))
        reply = copy_rows(env, env.cmd('JSON.COPY', SRC, '$.value', DST, '$.items[*].v', 'XX'))
        env.assertEqual({row[0] for row in reply}, {"$['items'][0]['v']", "$['items'][1]['v']"})
        env.assertTrue(all(row[1] == 'null' for row in reply))
        env.expect('JSON.COPY', SRC, '$.value', DST, '$.items[?(@.v == 99)].v', 'XX').equal(copy_response(env, []))
        put(env, SRC, {'a': {'child': 1, 'x': 2}, 'b': 0})
        env.expect('JSON.COPY', SRC, '$.a', SRC, "$..['a','child','child']").equal(copy_response(env, []))
        env.assertEqual(get(env, SRC), {'a': {'child': 1, 'x': 2}, 'b': 0})
        env.expect('JSON.COPY', SRC, '$.a', SRC, "$['a','b','b']").equal(copy_response(env, [
            ["$['b']", '{"child":1,"x":2}']]))
        put(env, DST, {'a': {'child': 0}})
        env.expect('JSON.COPY', SRC, '$.a', DST, "$..['a','child','child']").equal(copy_response(env, [
            ["$['a']", '{"child":1,"x":2}']]))
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_creation_results_describe_combined_branches():
    env = Env(decodeResponses=True)
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    try:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
        put(env, SRC, {})
        put(env, DST, {'a': {}})
        rows = copy_rows(env, env.cmd('JSON.COPY', SRC, '$', DST, '$..a.a'))
        env.assertEqual({path: json.loads(value) for path, value in rows}, {
            "$['a']['a']": {'a': {}}, "$['a']['a']['a']": {}})
        for path, value in rows:
            env.assertEqual(json.loads(env.cmd('JSON.GET', DST, path)), [json.loads(value)])
        put(env, DST, {'items': [{}, {}]})
        rows = copy_rows(env, env.cmd('JSON.COPY', SRC, '$', DST, '$.items[*].a.b'))
        env.assertEqual({path: json.loads(value) for path, value in rows}, {
            "$['items'][0]['a']['b']": {}, "$['items'][1]['a']['b']": {}})
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_validates_all_destinations_before_first_write():
    env = Env(decodeResponses=True)
    value, deep = 1, {'target': 0}
    for _ in range(100):
        value = {'x': value}
    for _ in range(30):
        deep = {'child': deep}
    put(env, SRC, value)
    before = {'shallow': {'target': 0}, 'deep': deep}
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    try:
        for auto_create in ['no', 'yes']:
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', auto_create)
            put(env, DST, before)
            env.cmd('PEXPIRE', DST, 60000)
            deadline = env.cmd('PEXPIRETIME', DST)
            env.expect('JSON.COPY', SRC, '$', DST, '$..target').raiseError().contains('recursion limit')
            env.assertEqual(get(env, DST), before)
            env.expect('PEXPIRETIME', DST).equal(deadline)
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_snapshot_and_packed_array_destinations():
    env = Env(decodeResponses=True)
    before = {'a': 1, 'b': 2}
    put(env, SRC, before)
    rows = copy_rows(env, env.cmd('JSON.COPY', SRC, '$', SRC, '$.*'))
    env.assertEqual(len(rows), 2)
    env.assertTrue(all(json.loads(value) == before for _, value in rows))
    env.assertEqual(get(env, SRC), {'a': before, 'b': before})
    for value in [{'x': 1}, None, 1.1]:
        put(env, SRC, value)
        put(env, DST, [1, 2, 3])
        rows = copy_rows(env, env.cmd('JSON.COPY', SRC, '$', DST, '$[*]'))
        env.assertEqual({path for path, _ in rows}, {'$[0]', '$[1]', '$[2]'})
        env.assertTrue(all(json.loads(serialized) == value for _, serialized in rows))
        env.assertEqual(get(env, DST), [value, value, value])


def test_json_copy_static_parent_validation_before_writes():
    env = Env(decodeResponses=True)
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    old_events = env.cmd('CONFIG', 'GET', 'notify-keyspace-events')[1]
    put(env, SRC, {'value': 42})
    try:
        env.cmd('CONFIG', 'SET', 'notify-keyspace-events', 'KEd')
        with env.getConnection().pubsub() as events:
            events.subscribe('__keyevent@0__:json.copy')
            events.get_message(timeout=1)
            for enabled in ['no', 'yes']:
                env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', enabled)
                cases = [({'a': value}, '$.a.x') for value in [1, None, False, 'text', [1, 2]]]
                cases += [({'arr': [1, 2, 3]}, path) for path in ['$.arr[0].x', '$.arr[-1].x']]
                for before, path in cases:
                    put(env, DST, before)
                    for options in [[], ['NX']]:
                        env.expect('JSON.COPY', SRC, '$.value', DST, path, *options).raiseError().contains(
                            'WRONGTYPE wrong type of path value - expected object')
                        env.assertEqual(get(env, DST), before)
                    env.expect('JSON.COPY', SRC, '$.value', DST, path, 'XX').equal(copy_response(env, []))
                    env.assertEqual(get(env, DST), before)
                env.assertEqual(events.get_message(timeout=0.1), None)
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)
        env.cmd('CONFIG', 'SET', 'notify-keyspace-events', old_events)


def test_json_copy_static_intermediate_indexes_and_dynamic_targets():
    env = Env(decodeResponses=True)
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    put(env, SRC, {'value': 42})
    before = [{'a': [1, 2]}, {'a': 2}]
    try:
        for enabled in ['no', 'yes']:
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', enabled)
            put(env, DST, before)
            for path in ['$[5].a', '$[5].a[0]', '$[0].a[5].b']:
                for options in [[], ['NX']]:
                    env.expect('JSON.COPY', SRC, '$.value', DST, path, *options).raiseError().contains(
                        'array index out of range')
                    env.assertEqual(get(env, DST), before)
                env.expect('JSON.COPY', SRC, '$.value', DST, path, 'XX').equal(copy_response(env, []))
            expect_copy(env, SRC, '$.value', DST, '$[-1].a')
            # The new static-path validation must not reject a dynamic query
            # just because another candidate has a scalar parent.
            put(env, DST, {'items': [{'x': 0}, 1]})
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.items[*].x').equal(copy_response(env, [
                ["$['items'][0]['x']", '42']]))
            env.assertEqual(get(env, DST), {'items': [{'x': 42}, 1]})
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_typed_reply_paths():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        old_auto = env.getConnection().config_get('json-auto-create-deep-paths')['json-auto-create-deep-paths']
        try:
            put(env, SRC, {'value': [10, 20]})
            for enabled in ['no', 'yes']:
                env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', enabled)
                for options in [[], ['XX']]:
                    for before, path, expected in [
                        ({'arr': [1, 2]}, '$.arr[-1]', "$['arr'][1]"),
                        ({'arr': {'0': 1}}, "$.arr['0']", "$['arr']['0']"),
                    ]:
                        put(env, DST, before)
                        env.expect('JSON.COPY', SRC, '$.value', DST, path, *options).equal(copy_response(env, [
                            [expected, '[10,20]']]))
                        env.assertEqual(json.loads(env.cmd('JSON.PATH', DST, path)), [expected])
                for options in [[], ['NX']]:
                    for before, path, expected in [
                        ({'arr': [{}]}, "$.arr[0]['0']", "$['arr'][0]['0']"),
                        ({'arr': {'0': {}}}, "$.arr['0']['a,b']", "$['arr']['0']['a,b']"),
                    ]:
                        put(env, DST, before)
                        env.expect('JSON.COPY', SRC, '$.value', DST, path, *options).equal(copy_response(env, [
                            [expected, '[10,20]']]))
                        env.assertEqual(json.loads(env.cmd('JSON.PATH', DST, path)), [expected])
                        env.assertEqual(json.loads(env.cmd('JSON.GET', DST, path)), [[10, 20]])
            # Missing levels, including a numeric object key, are appended as Keys.
            put(env, DST, {'arr': [{}, {}]})
            rows = copy_rows(env, env.cmd('JSON.COPY', SRC, '$.value', DST, "$.arr[*].new['0']"))
            env.assertEqual({row[0] for row in rows}, {
                "$['arr'][0]['new']['0']", "$['arr'][1]['new']['0']"})
            env.assertTrue(all(row[1] == '[10,20]' for row in rows))
        finally:
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_reply_shape_and_resp2_match_order():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        old_auto = env.getConnection().config_get('json-auto-create-deep-paths')['json-auto-create-deep-paths']
        try:
            put(env, SRC, 42)
            for enabled in ['no', 'yes']:
                env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', enabled)
                for options in [[], ['XX']]:
                    put(env, DST, [0, 1, 2])
                    env.expect('JSON.COPY', SRC, '$', DST, '$[1,0,1,2,0]', *options).equal(copy_response(env, [
                        ['$[1]', '42'], ['$[0]', '42'], ['$[2]', '42']]))
                # Prune the child, but retain the first occurrence of each surviving target.
                put(env, DST, {'a': {'child': 0}, 'b': 1})
                env.expect('JSON.COPY', SRC, '$', DST, "$..['b','child','a','b']").equal(copy_response(env, [
                    ["$['b']", '42'], ["$['a']", '42']]))
                put(env, DST, {'a': 1, 'b': 2, 'c': 3})
                env.expect('JSON.COPY', DST, '$.a', DST, "$['c','a','b','c']").equal(copy_response(env, [
                    ["$['c']", '1'], ["$['b']", '1']]))
            # New destinations must interleave with replacements in match order.
            for options, indices in [([], [2, 0, 1]), (['NX'], [2, 0]), (['XX'], [1])]:
                put(env, DST, {'items': [{}, {'v': 1}, {}]})
                env.expect('JSON.COPY', SRC, '$', DST, '$.items[2,0,1,2].v', *options).equal(copy_response(env, [
                    [f"$['items'][{index}]['v']", '42'] for index in indices]))
            put(env, SRC, {})
            put(env, DST, {'a': {}})
            env.expect('JSON.COPY', SRC, '$', DST, '$..a.a').equal(copy_response(env, [
                ["$['a']['a']", '{"a":{}}'], ["$['a']['a']['a']", '{}']]))
        finally:
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_protocol_map_and_flat_array():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        put(env, SRC, {'value': None})
        env.cmd('DEL', DST)
        empty = {} if protocol == 3 else []
        env.expect('JSON.COPY', SRC, '$.value', DST, '$', 'XX').equal(empty)
        env.expect('EXISTS', DST).equal(0)
        # JSON null is serialized text, distinct from a failed assignment's RESP null.
        root_reply = {'$': 'null'} if protocol == 3 else ['$', 'null']
        env.expect('JSON.COPY', SRC, '$.value', DST, '$', 'NX').equal(root_reply)
        env.expect('JSON.COPY', SRC, '$.value', DST, '$', 'NX').equal(empty)
        put(env, DST, {'a': 1, 'b': 2})
        reply = {"$['b']": 'null', "$['a']": 'null'} if protocol == 3 else [
            "$['b']", 'null', "$['a']", 'null']
        env.expect('JSON.COPY', SRC, '$.value', DST, "$['b','a','b']").equal(reply)
        env.expect('JSON.COPY', DST, '$', DST, '$').equal(empty)
        # A manually emitted map must not leave a second reply on the connection.
        env.assertTrue(env.cmd('PING'))
