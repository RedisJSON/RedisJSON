import json
from RLTest import Env


def check_invalid_utf8(protocol):
    env = Env(protocol=protocol, decodeResponses=True)
    key = 'utf8{test}'
    cases = [
        (('JSON.TYPE',), {'a': 1}),
        (('JSON.STRLEN',), 'abc'),
        (('JSON.ARRLEN',), [1, 2]),
        (('JSON.OBJKEYS',), {'a': 1}),
        (('JSON.OBJLEN',), {'a': 1}),
        (('JSON.DEBUG', 'MEMORY'), {'a': 1}),
        (('JSON.CLEAR',), {'a': 1}),
        (('JSON.CLEAR',), [1, 2]),
        (('JSON.CLEAR',), 42),
        (('JSON.ARRPOP',), [1, 2]),
    ]
    for command, doc in cases:
        env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
        for path in [b'\xff', b'$.\xff']:
            env.expect(*command, key, path).raiseError().contains("Couldn't parse as UTF-8 string")
            env.assertEqual(json.loads(env.cmd('JSON.GET', key)), doc)

    doc = {'FORMAT': [1, 2]}
    env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
    env.expect('JSON.ARRPOP', key, 'FORMAT', b'\xff').raiseError().contains("Couldn't parse as UTF-8 string")
    env.assertEqual(json.loads(env.cmd('JSON.GET', key)), doc)
    # A lone FORMAT remains a valid legacy path, not a missing option value.
    env.expect('JSON.ARRPOP', key, 'FORMAT').equal('2')
    env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'FORMAT': [1]})

    # Omitting an optional path must still select the root.
    for command, doc in cases:
        if command[0] in ['JSON.CLEAR', 'JSON.ARRPOP']:
            continue
        env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
        env.assertEqual(env.cmd(*command, key), env.cmd(*command, key, '.'))
    env.expect('JSON.SET', key, '$', '{"a":1}').ok()
    env.expect('JSON.CLEAR', key).equal(1)
    env.expect('JSON.GET', key).equal('{}')
    env.expect('JSON.SET', key, '$', '[1,2]').ok()
    env.expect('JSON.ARRPOP', key).equal('2')
    env.expect('JSON.GET', key).equal('[1]')


def test_invalid_utf8_resp2():
    check_invalid_utf8(2)


def test_invalid_utf8_resp3():
    check_invalid_utf8(3)
