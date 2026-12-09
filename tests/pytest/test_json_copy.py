import json
from RLTest import Env


SRC = '{copy}:source'
DST = '{copy}:destination'


def put(env, key, value):
    env.expect('JSON.SET', key, '$', json.dumps(value)).ok()


def get(env, key):
    return json.loads(env.cmd('JSON.GET', key))


def test_json_copy_values_and_conditions():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        for value in [None, False, 0, 'hello', {}, [], {'city': 'Haifa'}, [1, 2]]:
            put(env, SRC, {'value': value})
            put(env, DST, {'keep': 1, 'target': {}})
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.target', 'NX').equal(None)
            env.assertEqual(get(env, DST), {'keep': 1, 'target': {}})
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.target', 'XX').ok()
            env.assertEqual(get(env, DST), {'keep': 1, 'target': value})
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.missing', 'XX').equal(None)
            env.expect('JSON.COPY', SRC, '$.value', DST, '$.missing', 'nx').ok()
            env.assertEqual(get(env, SRC), {'value': value})
            env.assertEqual(get(env, DST)['missing'], value)
        env.expect('JSON.SET', SRC, '$.value[0]', '99').ok()
        env.assertEqual(get(env, DST)['target'], [1, 2])


def test_json_copy_same_key_and_overlap():
    env = Env(decodeResponses=True)
    put(env, SRC, {'a': {'x': 1}})
    env.expect('JSON.COPY', SRC, '$.a', SRC, '$.a.backup').ok()
    env.assertEqual(get(env, SRC), {'a': {'x': 1, 'backup': {'x': 1}}})
    env.expect('JSON.COPY', SRC, '$.a.backup', SRC, '$').ok()
    env.assertEqual(get(env, SRC), {'x': 1})
    env.expect('JSON.COPY', SRC, '$.x', SRC, "$['x']", 'XX').ok()
    env.expect('JSON.COPY', SRC, '$.x', SRC, '.x', 'NX').equal(None)
    env.assertEqual(get(env, SRC), {'x': 1})


def test_json_copy_array_elements_and_literal_keys():
    env = Env(decodeResponses=True)
    put(env, SRC, {'values': [10, 20, 30], '*': {'city': 'Haifa'}})
    put(env, DST, {'items': [1, 2, 3]})
    env.expect('JSON.COPY', SRC, '$.values[-1]', DST, '$.items[0]').ok()
    env.assertEqual(get(env, DST), {'items': [30, 2, 3]})
    env.expect('JSON.COPY', SRC, "$['*']", DST, '$.items[1]').ok()
    env.assertEqual(get(env, DST), {'items': [30, {'city': 'Haifa'}, 3]})
    before = get(env, DST)
    env.expect('JSON.COPY', SRC, '$', DST, '$.items[9]').raiseError().contains('index out of range')
    env.assertEqual(get(env, DST), before)


def test_json_copy_creation_and_ttl():
    env = Env(decodeResponses=True)
    put(env, SRC, {'value': 42})
    env.cmd('PEXPIRE', SRC, 60000)
    env.expect('JSON.COPY', SRC, '$', DST, '$', 'XX').equal(None)
    env.expect('EXISTS', DST).equal(0)
    env.expect('JSON.COPY', SRC, '$', DST, '$', 'NX').ok()
    env.expect('PTTL', DST).equal(-1)
    env.cmd('PEXPIRE', DST, 60000)
    deadline = env.cmd('PEXPIRETIME', DST)
    env.expect('JSON.COPY', SRC, '$.value', DST, '$').ok()
    env.expect('PEXPIRETIME', DST).equal(deadline)
    env.assertEqual(get(env, DST), 42)
    put(env, DST, {})
    env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'no')
    env.expect('JSON.COPY', SRC, '$.value', DST, '$.a.b').equal(None)
    env.assertEqual(get(env, DST), {})
    env.cmd('DEL', DST)
    env.expect('JSON.COPY', SRC, '$.value', DST, '$.a.b').raiseError().contains('root')
    env.expect('EXISTS', DST).equal(0)
    env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
    env.expect('JSON.COPY', SRC, '$.value', DST, '$.a.b').ok()
    env.assertEqual(get(env, DST), {'a': {'b': 42}})


def test_json_copy_errors_leave_destination_unchanged():
    env = Env(decodeResponses=True)
    put(env, SRC, {'value': None})
    put(env, DST, {'target': 'keep'})
    env.cmd('PEXPIRE', DST, 60000)
    deadline = env.cmd('PEXPIRETIME', DST)
    env.expect('JSON.COPY', '{copy}:absent', '$', DST, '$.target').raiseError().contains('source key')
    env.expect('JSON.COPY', SRC, '$.missing', DST, '$.target', 'NX').raiseError().contains('source path')
    for path in ['$.*', '$..value', '$[0:1]', '$[0,0]', '$[?(@)]', '$.value + 1']:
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
    env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
    env.expect('JSON.COPY', SRC, '$', DST, '$' + '.missing' * 30).raiseError().contains('recursion limit')
    env.assertEqual(get(env, DST), target)


def test_json_copy_emits_only_copy_event_on_destination():
    env = Env(decodeResponses=True)
    put(env, SRC, {'value': 1})
    put(env, DST, {'target': 0})
    env.cmd('CONFIG', 'SET', 'notify-keyspace-events', 'KEd')
    with env.getConnection().pubsub() as events:
        events.subscribe('__keyevent@0__:json.copy', '__keyevent@0__:json.set')
        for _ in range(2):
            events.get_message(timeout=1)
        env.expect('JSON.COPY', SRC, '$.value', DST, '$.target').ok()
        message = events.get_message(timeout=1)
        env.assertTrue(message is not None)
        env.assertEqual(message['channel'], '__keyevent@0__:json.copy')
        env.assertEqual(message['data'], DST)
        env.assertEqual(events.get_message(timeout=0.1), None)
        env.expect('JSON.COPY', SRC, '$.value', DST, '$.target', 'NX').equal(None)
        env.expect('JSON.COPY', SRC, '$.missing', DST, '$.target').raiseError()
        env.assertEqual(events.get_message(timeout=0.1), None)


def test_json_copy_source_queries():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        put(env, SRC, {'users': [{'id': 42, 'value': {'city': 'Haifa'}},
                                {'id': 43, 'value': {'city': 'Paris'}}]})
        put(env, DST, {'target': 'keep'})
        for path in ['$.users[?(@.id == 42)].value', '$.users[0:1].value',
                     '$.users[0].value.*', '$..users[?(@.id == 42)].value']:
            env.expect('JSON.COPY', SRC, path, DST, '$.target').ok()
            expected = 'Haifa' if path.endswith('.*') else {'city': 'Haifa'}
            env.assertEqual(get(env, DST), {'target': expected})
        # A whole container is one match, regardless of its number of elements.
        env.expect('JSON.COPY', SRC, '$.users', DST, '$.target').ok()
        env.assertEqual(get(env, DST)['target'], get(env, SRC)['users'])
        # A query source is captured before an overlapping destination replaces it.
        env.expect('JSON.COPY', SRC, '$.users[?(@.id == 42)].value', SRC, '$').ok()
        env.assertEqual(get(env, SRC), {'city': 'Haifa'})
        for value in [None, False, 0, '', [], {}]:
            put(env, SRC, {'value': value})
            env.expect('JSON.COPY', SRC, '$.*', DST, '$.target').ok()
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
