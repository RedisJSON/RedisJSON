from common import *


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def test_clear_root(env):
    for key in _both_policies(env, '{"minProperties":1,"minItems":1,"minimum":1}'):
        for doc in ('{"id":1}', '[1]', '1', '1.5'):
            env.expect('JSON.SET', key, '$', doc).ok()
            for args in ((), ('.',), ('$',)):
                env.expect('JSON.CLEAR', key, *args).error().contains("Schema 'rule' failed at $:")
                env.expect('JSON.GET', key).equal(doc)
        env.expect('JSON.SET', key, '$', '"text"').ok()
        env.expect('JSON.CLEAR', key).equal(0)


def test_clear_atomic_recursive(env):
    schema = '{"properties":{"nested":{"properties":{"n":{"minimum":1}}}}}'
    doc = '{"n":2,"nested":{"n":3}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('EXPIRE', key, 600).true()
        expiry = env.cmd('PEXPIRETIME', key)
        env.expect('JSON.CLEAR', key, '$..n').error().contains("$['nested']['n']")
        env.expect('JSON.GET', key).equal(doc)
        env.expect('PEXPIRETIME', key).equal(expiry)
        env.expect('JSON.CLEAR', key, '.n').equal(1)
        env.expect('JSON.GET', key, '.n').equal('0')


def test_clear_final_state(env):
    schema = '{"if":{"properties":{"a":{"const":0}}},"then":{"properties":{"b":{"const":0}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":2,"b":3,"keep":true}').ok()
        env.expect('JSON.CLEAR', key, '$.a').error().contains("Schema 'rule'")
        env.expect('JSON.CLEAR', key, '$["a","b","a","keep"]').equal(2)
        env.expect('JSON.GET', key).equal('{"a":0,"b":0,"keep":true}')
        env.expect('JSON.CLEAR', key, '$.*').equal(0)


def test_clear_containers_and_nested_matches(env):
    schema = '{"properties":{"obj":{"minProperties":1},"arr":{"minItems":1}}}'
    for key in _both_policies(env, schema):
        doc = '{"obj":{"x":1},"arr":[1,2]}'
        env.expect('JSON.SET', key, '$', doc).ok()
        for path in ('$.obj', '$.arr', '$..*'):
            env.expect('JSON.CLEAR', key, path).error().contains("Schema 'rule'")
            env.expect('JSON.GET', key).equal(doc)
        env.expect('JSON.SET', key, '$', '{"other":{"x":1},"nums":[1,2],"f":1.5}').ok()
        env.expect('JSON.CLEAR', key, '$..*').equal(3)
        env.expect('JSON.GET', key).equal('{"other":{},"nums":[],"f":0.0}')


def test_clear_policies_and_noops(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '{"age":-1,"n":5,"z":0}').ok()
    _both_policies(env, '{"properties":{"age":{"minimum":1}}}')
    env.expect('JSON.CLEAR', 'strict:1', '$.missing').equal(0)
    env.expect('JSON.CLEAR', 'strict:1', '$.z').equal(0)
    env.expect('JSON.CLEAR', 'strict:1', '$.n').error().contains("$['age']")
    env.expect('JSON.CLEAR', 'partial:1', '$.n').equal(1)
    env.expect('JSON.CLEAR', 'partial:1', '$.age').error().contains("$['age']")


def test_clear_packed_element_fails_before_writes(env):
    for key in _both_policies(env, 'true'):
        doc = '[[1,2],[[3]]]'
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.CLEAR', key, '$[*][*]').error().contains('bad object type')
        env.expect('JSON.GET', key).equal(doc)
        env.expect('JSON.CLEAR', key, '$').equal(1)
        env.expect('JSON.GET', key).equal('[]')
