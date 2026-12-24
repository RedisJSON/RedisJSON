import json
import random
import re
import redis
from RLTest import Env


SRC = '{copy}:source'
DST = '{copy}:destination'
REF = '{copy}:reference'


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


def _outcome(env, *args):
    try:
        return env.cmd(*args), None
    except redis.exceptions.ResponseError as e:
        return None, str(e)


def _document(env, key):
    # [document], or None for a missing key, so a stored JSON null stays distinct.
    value = env.cmd('JSON.GET', key)
    return None if value is None else [json.loads(value)]


def _paths(env, key, path):
    paths = env.cmd('JSON.PATH', key, path)
    return [] if paths is None else json.loads(paths)


# Member names for the random documents; '0' is an object key that looks like an index.
NAMES = ['a', 'b', 'c', '0', 'k.x', "q'"]

# Queries, legacy paths and missing members, mixed in with concrete paths taken from the document.
DESTINATIONS = [
    '$', '$.*', '$..*', '$..a', '$..[0]', '$[*]', "$['a','b','a']", '$..[?(@ == 1)]', '$.a[*]',
    '$..b.c', '$.new', '$.a.new', '$.new.deeper', '.', '.a', '..a', '.new', '.a.new',
]


def _random_value(rng, depth):
    kind = rng.random()
    if depth == 0 or kind < 0.4:
        return rng.choice([None, True, False, 0, 1, -2.5, '', 'a', 'text'])
    if kind < 0.7:
        return [_random_value(rng, depth - 1) for _ in range(rng.randint(0, 3))]
    return {name: _random_value(rng, depth - 1) for name in rng.sample(NAMES, rng.randint(0, 3))}


def _random_destination(rng, env, key):
    if rng.random() < 0.4:
        return rng.choice(DESTINATIONS)
    base = rng.choice(['$'] + _paths(env, key, '$..*'))
    return rng.choice([base, base, base + "['new']", base + "['new']['deeper']", base + '[9]', base + '[-1]'])


# The static entries of DESTINATIONS in normalized form, so the test can walk them.
STATIC = {'.': '$', '$.new': "$['new']", '$.a.new': "$['a']['new']", '$.new.deeper': "$['new']['deeper']",
          '.a': "$['a']", '.new': "$['new']", '.a.new': "$['a']['new']"}
SEGMENT = r"\[('(?:[^'\\]|\\.)*'|-?\d+)\]"


def _member_of_non_object(document, path):
    """Whether a static path names a member of an existing scalar, array or null."""
    path = STATIC.get(path, path)
    if not re.fullmatch(r'\$(?:%s)*' % SEGMENT, path):
        return False
    node = document
    for segment in re.findall(SEGMENT, path):
        if segment.startswith("'"):
            if not isinstance(node, dict):
                return True
            name = re.sub(r'\\(.)', r'\1', segment[1:-1])
            if name not in node:
                return False
            node = node[name]
        else:
            index = int(segment)
            if not isinstance(node, list) or not -len(node) <= index < len(node):
                return False
            node = node[index]
    return False


def test_json_copy_matches_get_then_set():
    # JSON.COPY must leave the destination as JSON.SET of the JSON.GET source value would: the
    # same document, an error exactly when SET fails, and a non-empty reply exactly when SET
    # writes. Same-key copies capture the source first, so they compare documents only: COPY
    # skips writing a value onto itself, where SET still replies OK.
    env = Env(decodeResponses=True)
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    try:
        for seed in range(300):
            rng = random.Random(seed)
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', rng.choice(['no', 'yes']))
            put(env, SRC, _random_value(rng, 3))
            source_path = rng.choice(['$'] + _paths(env, SRC, '$..*'))
            value = json.dumps(json.loads(env.cmd('JSON.GET', SRC, source_path))[0])
            same_key = rng.random() < 0.3
            destination = SRC if same_key else DST
            if not same_key:
                if rng.random() < 0.15:
                    env.cmd('DEL', DST)
                else:
                    put(env, DST, _random_value(rng, 3))
            before = _document(env, destination)
            env.cmd('DEL', REF)
            if before is not None:
                put(env, REF, before[0])
            destination_path = _random_destination(rng, env, destination)
            option = rng.choice([[], ['NX'], ['XX']])
            message = 'seed=%d %s %s -> %s %s %s, before=%s' % (
                seed, SRC, source_path, destination, destination_path, option, json.dumps(before))

            copied, copy_error = _outcome(env, 'JSON.COPY', SRC, source_path, destination,
                                          destination_path, *option)
            set_reply, set_error = _outcome(env, 'JSON.SET', REF, destination_path, value, *option)

            if before is not None and option != ['XX'] and _member_of_non_object(before[0], destination_path):
                # Stricter than SET by design: SET skips a static member of a scalar, array or
                # null, while COPY rejects it before writing anything.
                env.assertContains('expected object', str(copy_error), message=message)
                env.assertEqual((set_reply, set_error), (None, None), message=message)
                env.assertEqual(_document(env, destination), before, message=message)
                continue
            env.assertEqual(copy_error is None, set_error is None,
                            message='%s: COPY %s, SET %s' % (message, copy_error, set_error))
            env.assertEqual(_document(env, destination), _document(env, REF), message=message)
            if copy_error is None and not same_key:
                rows = copy_rows(env, copied)
                env.assertEqual(bool(rows), set_reply == 'OK', message=message)
                # Each reported path holds the reported value once the copy is done.
                for path, serialized in rows:
                    env.assertEqual(json.loads(env.cmd('JSON.GET', destination, path)),
                                    [json.loads(serialized)], message='%s: %s' % (message, path))
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)


def test_json_copy_legacy_source_paths():
    env = Env(decodeResponses=True)
    put(env, SRC, {'a': 1, 'b': {'a': 2}, 'c': [10, 20]})
    for path in ['.a', 'a', '.b', '.c[1]', '.']:
        put(env, DST, {'t': 0})
        rows = copy_rows(env, env.cmd('JSON.COPY', SRC, path, DST, '$.t'))
        expected = json.loads(env.cmd('JSON.GET', SRC, path))
        env.assertEqual([(target, json.loads(value)) for target, value in rows], [("$['t']", expected)],
                        message=path)
        env.assertEqual(get(env, DST), {'t': expected}, message=path)
    # A legacy JSON.GET returns the first of several matches; COPY still requires exactly one.
    env.expect('JSON.GET', SRC, '..a').equal('1')
    put(env, DST, {'t': 0})
    env.expect('JSON.COPY', SRC, '..a', DST, '$.t').error().contains('source path must match exactly one value')
    env.expect('JSON.COPY', SRC, '.missing', DST, '$.t').error().contains('source path does not exist')
    env.expect('JSON.COPY', SRC, '.a.b', DST, '$.t').error().contains('source path does not exist')
    env.assertEqual(get(env, DST), {'t': 0})


COPY_LIB = """#!lua name=json_copy_test
redis.register_function('copy_rw', function(keys, args)
    return redis.call('JSON.COPY', keys[1], args[1], keys[2], args[2])
end)
redis.register_function{function_name='copy_ro', flags={'no-writes'}, callback=function(keys, args)
    return redis.call('JSON.COPY', keys[1], args[1], keys[2], args[2])
end}
"""


def test_json_copy_in_transactions_scripts_and_oom():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    put(env, SRC, {'v': {'k': 1}, 'w': 2})
    put(env, DST, {'t': 0})

    # A transaction copies the value as of its position, and a failing COPY does not abort it.
    with con.pipeline(transaction=True) as pipe:
        pipe.execute_command('JSON.SET', SRC, '$.v.k', '5')
        pipe.execute_command('JSON.COPY', SRC, '$.v', DST, '$.t')
        pipe.execute_command('JSON.COPY', SRC, '$.missing', DST, '$.t')
        pipe.execute_command('JSON.COPY', SRC, '$.w', DST, '$.t.k')
        pipe.execute_command('JSON.SET', SRC, '$.v.k', '6')
        pipe.execute_command('JSON.GET', DST)
        res = pipe.execute(raise_on_error=False)
    env.assertEqual(res[0], 'OK')
    env.assertEqual(res[1], copy_response(env, [["$['t']", '{"k":5}']]))
    env.assertContains('source path does not exist', str(res[2]))
    env.assertEqual(res[3], copy_response(env, [["$['t']['k']", '2']]))
    env.assertEqual(json.loads(res[5]), {'t': {'k': 2}})

    # WATCH on the destination aborts the transaction; the source is only read.
    for watched, aborted in [(DST, True), (SRC, False)]:
        with con.pipeline(transaction=True) as pipe:
            pipe.watch(watched)
            con.execute_command('JSON.COPY', SRC, '$.w', DST, '$.t')
            pipe.multi()
            pipe.ping()
            try:
                pipe.execute()
                result = False
            except redis.WatchError:
                result = True
        env.assertEqual(result, aborted, message=watched)

    # Scripts get a flat array on RESP2 and a map on RESP3. Read-only callers are refused.
    put(env, DST, {'t': 0})
    for resp, expected in [(2, ["$['t']", '2']), (3, {'map': {"$['t']": '2'}})]:
        script = ('redis.setresp(%d); return cjson.encode(redis.call("JSON.COPY", KEYS[1], ARGV[1], '
                  'KEYS[2], ARGV[2]))' % resp)
        env.assertEqual(json.loads(env.cmd('EVAL', script, 2, SRC, DST, '$.w', '$.t')), expected)
    con.execute_command('FUNCTION', 'LOAD', 'REPLACE', COPY_LIB)
    try:
        put(env, DST, {'t': 0})
        script = 'return redis.call("JSON.COPY", KEYS[1], ARGV[1], KEYS[2], ARGV[2])'
        for args, error in [
            (['EVAL_RO', script], 'Write commands are not allowed from read-only scripts'),
            (['EVAL', '#!lua flags=no-writes\n' + script], 'Write commands are not allowed from read-only scripts'),
            (['FCALL', 'copy_ro'], 'Write commands are not allowed from read-only scripts'),
            (['FCALL_RO', 'copy_ro'], 'Write commands are not allowed from read-only scripts'),
            (['FCALL_RO', 'copy_rw'], 'Can not execute a script with write flag using *_ro command'),
        ]:
            env.expect(*args, 2, SRC, DST, '$.w', '$.t').error().contains(error)
            env.assertEqual(get(env, DST), {'t': 0}, message=args[0])
        env.expect('FCALL', 'copy_rw', 2, SRC, DST, '$.w', '$.t').equal(copy_response(env, [["$['t']", '2']]))
    finally:
        con.execute_command('FUNCTION', 'DELETE', 'json_copy_test')

    # JSON.COPY is deny-oom, so it is refused even when it would write nothing.
    put(env, DST, {'t': 0})
    try:
        con.execute_command('CONFIG', 'SET', 'maxmemory', 1)
        for option in [[], ['NX'], ['XX']]:
            env.expect('JSON.COPY', SRC, '$.w', DST, '$.t', *option).error().contains('maxmemory')
        env.assertEqual(get(env, SRC), {'v': {'k': 6}, 'w': 2})
    finally:
        con.execute_command('CONFIG', 'SET', 'maxmemory', 0)
    env.assertEqual(get(env, DST), {'t': 0})


def test_json_copy_client_tracking():
    env = Env(decodeResponses=True)
    con = env.getConnection()
    put(env, SRC, {'v': 1})
    put(env, DST, {'t': 0})
    sub = con.pubsub()
    sub.subscribe('__redis__:invalidate')
    env.assertEqual(sub.get_message(timeout=1)['type'], 'subscribe')
    tracked = redis.Redis(connection_pool=con.connection_pool, single_connection_client=True)
    try:
        tracked.execute_command('CLIENT', 'TRACKING', 'ON', 'REDIRECT', con.client_list(_type='pubsub')[0]['id'])
        for key in [SRC, DST]:
            tracked.execute_command('JSON.GET', key)
        # Only the destination changes, so only the destination is invalidated.
        expect_copy(env, SRC, '$.v', DST, '$.t')
        msg = sub.get_message(timeout=1)
        env.assertEqual(msg and msg['data'], [DST])
        env.assertIsNone(sub.get_message(timeout=0.2))
        tracked.execute_command('JSON.GET', DST)
        env.expect('JSON.COPY', SRC, '$.missing', DST, '$.t').error()
        env.assertIsNone(sub.get_message(timeout=0.2))
    finally:
        tracked.close()
        sub.close()


def test_json_copy_refused_on_replica():
    env = Env(decodeResponses=True)
    if not env.useSlaves:
        env.skip()
    env.skipOnCluster()
    master, replica = env.getConnection(), env.getSlaveConnection()
    master.execute_command('JSON.SET', SRC, '$', '{"v":1}')
    master.execute_command('JSON.SET', DST, '$', '{"t":0}')
    env.assertEqual(master.execute_command('WAIT', 1, 10000), 1)
    for option in [[], ['NX'], ['XX']]:
        try:
            replica.execute_command('JSON.COPY', SRC, '$.v', DST, '$.t', *option)
            env.assertTrue(False, message='replica accepted JSON.COPY %s' % option)
        except redis.exceptions.ReadOnlyError:
            pass
    env.assertEqual(json.loads(replica.execute_command('JSON.GET', DST)), {'t': 0})


def test_json_copy_survives_reload_and_copies_stay_independent():
    env = Env(decodeResponses=True)
    value = {'k': [1, 2, {'z': 's'}], 'n': 1.5}
    put(env, SRC, {'v': value})
    put(env, DST, {'t': 0})
    expect_copy(env, SRC, '$.v', DST, '$.t')
    expect_copy(env, SRC, '$.v', SRC, '$.v2')
    expect_copy(env, DST, '$.t', DST, '$.t2')
    env.cmd('DEBUG', 'RELOAD')
    env.assertEqual(get(env, SRC), {'v': value, 'v2': value})
    env.assertEqual(get(env, DST), {'t': value, 't2': value})
    # Every copy is its own value: changing one leaves the others alone.
    env.cmd('JSON.STRAPPEND', SRC, '$.v.k[2].z', '"!"')
    env.cmd('JSON.ARRAPPEND', SRC, '$.v2.k', '9')
    env.cmd('JSON.SET', DST, '$.t.k[2].z', '"changed"')
    env.cmd('JSON.NUMINCRBY', DST, '$.t2.n', '1')
    env.assertEqual(get(env, SRC), {'v': {'k': [1, 2, {'z': 's!'}], 'n': 1.5},
                                    'v2': {'k': [1, 2, {'z': 's'}, 9], 'n': 1.5}})
    env.assertEqual(get(env, DST), {'t': {'k': [1, 2, {'z': 'changed'}], 'n': 1.5},
                                    't2': {'k': [1, 2, {'z': 's'}], 'n': 2.5}})


def test_json_copy_number_only_arrays_stay_independent():
    env = Env(decodeResponses=True)
    # Arrays holding only numbers have a compact form: copies of them and of their
    # elements are still separate values, and a copy into one changes only that array.
    put(env, SRC, {'i': [1, 2, 3], 'f': [1.5, 2.5], 'big': [1, 2 ** 40], 'o': {'z': 1}})
    put(env, DST, {'t': 0})
    expect_copy(env, SRC, '$.i', DST, '$.t')
    expect_copy(env, SRC, '$.f', SRC, '$.f2')
    expect_copy(env, SRC, '$.big[1]', DST, '$.n')
    expect_copy(env, SRC, '$.f[1]', SRC, '$.i[0]')
    expect_copy(env, SRC, '$.o', SRC, '$.f[0]')
    env.cmd('DEBUG', 'RELOAD')
    env.cmd('JSON.ARRAPPEND', DST, '$.t', '"s"')
    env.cmd('JSON.NUMINCRBY', DST, '$.t[0]', '0.5')
    env.cmd('JSON.NUMMULTBY', DST, '$.n', 2)
    env.cmd('JSON.ARRPOP', SRC, '$.f2')
    env.cmd('JSON.ARRINSERT', SRC, '$.i', 0, '-1')
    env.assertEqual(get(env, SRC), {'i': [-1, 2.5, 2, 3], 'f': [{'z': 1}, 2.5], 'big': [1, 2 ** 40],
                                    'o': {'z': 1}, 'f2': [1.5]})
    env.assertEqual(get(env, DST), {'t': [1.5, 2, 3, 's'], 'n': 2 ** 41})


def test_json_copy_deep_documents():
    env = Env(decodeResponses=True)
    # 127 nesting levels: the deepest document JSON.SET accepts.
    depth = 127
    arr, obj = '{copy}:deep_arr', '{copy}:deep_obj'
    deep_arr = '[' * depth + '1' + ']' * depth
    deep_obj = '{"a":' * (depth - 1) + '{"leaf":1}' + '}' * (depth - 1)
    leaf_arr, leaf_obj = '$' + '[0]' * depth, '$' + '.a' * (depth - 1) + '.leaf'
    env.expect('JSON.SET', arr, '$', deep_arr).ok()
    env.expect('JSON.SET', obj, '$', deep_obj).ok()
    # The deepest documents copy whole to a key root; one level lower is over the limit.
    for key, document, child in [(arr, deep_arr, '$[0]'), (obj, deep_obj, '$.a')]:
        env.cmd('DEL', DST)
        expect_copy(env, key, '$', DST, '$')
        env.assertEqual(env.cmd('JSON.GET', DST), document)
        env.expect('JSON.COPY', key, '$', DST, child).error().contains('recursion limit')
        env.assertEqual(env.cmd('JSON.GET', DST), document)
    put(env, DST, {'x': 0})
    expect_copy(env, arr, '$[0]', DST, '$.x')
    expect_copy(env, arr, leaf_arr, DST, '$.y')
    expect_copy(env, obj, leaf_obj, DST, '$.z')
    env.assertEqual(get(env, DST), {'x': json.loads(deep_arr)[0], 'y': 1, 'z': 1})
    # Destinations at the deepest level take scalars only.
    put(env, SRC, {'s': 'x', 'e': {}, 'l': []})
    expect_copy(env, SRC, '$.s', obj, leaf_obj)
    expect_copy(env, SRC, '$.s', obj, '$' + '.a' * (depth - 1) + '.new')
    expect_copy(env, SRC, '$.s', arr, leaf_arr)
    for key, path, source in [(obj, leaf_obj, '$.e'), (arr, leaf_arr, '$.l')]:
        before = env.cmd('JSON.GET', key)
        env.expect('JSON.COPY', SRC, source, key, path).error().contains('recursion limit')
        env.assertEqual(env.cmd('JSON.GET', key), before)
    env.assertEqual(json.loads(env.cmd('JSON.GET', obj, '$' + '.a' * (depth - 1))), [{'leaf': 'x', 'new': 'x'}])
    # Auto-created chains stop at the same limit.
    old_auto = env.cmd('CONFIG', 'GET', 'json-auto-create-deep-paths')[1]
    try:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
        put(env, DST, {})
        env.expect('JSON.COPY', SRC, '$.s', DST, '$' + '.m' * (depth + 1)).error().contains('recursion limit')
        env.assertEqual(get(env, DST), {})
        expect_copy(env, SRC, '$.s', DST, '$' + '.m' * depth)
        env.assertEqual(env.cmd('JSON.GET', DST), '{"m":' * (depth - 1) + '{"m":"x"}' + '}' * (depth - 1))
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', old_auto)
    # A recursive destination keeps only the outermost of nested matches.
    env.expect('JSON.COPY', SRC, '$.s', obj, '$..a').equal(copy_response(env, [("$['a']", '"x"')]))
    env.assertEqual(get(env, obj), {'a': 'x'})
    # Copying a value onto its own parent removes one level.
    env.expect('JSON.SET', arr, '$', deep_arr).ok()
    expect_copy(env, arr, '$[0][0]', arr, '$[0]')
    env.assertEqual(env.cmd('JSON.GET', arr), deep_arr[1:-1])


def test_json_copy_wide_documents():
    env = Env(decodeResponses=True)
    n = 20000
    last = n - 1
    doc = {'arr': list(range(n)), 'obj': {'k%d' % i: i for i in range(n)}}
    put(env, REF, doc)
    # Wide values copy whole, and the copies are independent of the originals.
    env.cmd('DEL', DST)
    expect_copy(env, REF, '$', DST, '$')
    env.assertEqual(get(env, DST), doc)
    expect_copy(env, REF, '$.arr', REF, '$.arr2')
    expect_copy(env, REF, '$.obj', REF, '$.obj2')
    env.cmd('JSON.ARRAPPEND', REF, '$.arr2', '"s"')
    env.cmd('JSON.DEL', REF, '$.obj2.k0')
    env.assertEqual(get(env, REF), dict(doc, arr2=doc['arr'] + ['s'],
                                        obj2={k: v for k, v in doc['obj'].items() if k != 'k0'}))
    # One small value into 20k destinations, reported in document order.
    put(env, SRC, {'s': 'x'})
    arr = ["$['arr'][%d]" % i for i in range(n)]
    obj = ["$['obj']['k%d']" % i for i in range(n)]
    all_x = dict(doc, arr=['x'] * n)
    for path, options, paths, after in [
        ('$.arr[*]', [], arr, all_x), ('$.arr[?(@ >= 0)]', [], arr, all_x),
        ('$.obj.*', ['XX'], obj, dict(doc, obj=dict.fromkeys(doc['obj'], 'x'))),
        ('$..*', [], ["$['arr']", "$['obj']"], {'arr': 'x', 'obj': 'x'}),
    ]:
        put(env, DST, doc)
        rows = copy_rows(env, env.cmd('JSON.COPY', SRC, '$.s', DST, path, *options))
        env.assertEqual([p for p, _ in rows], paths, message=path)
        env.assertTrue(all(v == '"x"' for _, v in rows), message=path)
        env.assertEqual(get(env, DST), after, message=path)
    # Boundary indexes and members, and filters matching the last element.
    put(env, DST, doc)
    for path, paths in [
        ('$.arr[?(@ == %d)]' % last, arr[-1:]), ('$.arr[-%d]' % n, arr[:1]),
        ('$.obj[?(@ == %d)]' % last, obj[-1:]), ('$..k%d' % (last - 1), obj[-2:-1]),
        ('$.obj.k%d' % n, ["$['obj']['k%d']" % n]),
    ]:
        rows = copy_rows(env, env.cmd('JSON.COPY', SRC, '$.s', DST, path))
        env.assertEqual([p for p, _ in rows], paths, message=path)
    # As with JSON.SET, a filter matching nothing and an index past the end are errors.
    env.expect('JSON.COPY', SRC, '$.s', DST, '$.arr[?(@ < 0)]').error().contains('wrong static path')
    env.expect('JSON.COPY', SRC, '$.s', DST, '$.arr[%d]' % n).error().contains('index out of range')
    expected = dict(doc, arr=['x'] + doc['arr'][1:last] + ['x'],
                    obj=dict(doc['obj'], **{'k%d' % (last - 1): 'x', 'k%d' % last: 'x', 'k%d' % n: 'x'}))
    env.assertEqual(get(env, DST), expected)
