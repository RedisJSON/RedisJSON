import json

from common import *


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:{1}', 'strict:{1}')


def test_mset_rejects_before_any_write(env):
    first, last = _both_policies(env, '{"required":["id"],"properties":{"id":{"minimum":1}}}')
    env.expect('JSON.SET', first, '$', '{"id":1}').ok()
    env.expect('EXPIRE', first, 600).true()
    deadline = env.cmd('PEXPIRETIME', first)
    env.expect('JSON.MSET', 'free:{1}', '$', '1', first, '$.id', '2',
               last, '$', '{"id":0}').error().contains("Schema 'rule' failed at $['id']")
    env.expect('EXISTS', 'free:{1}', last).equal(0)
    env.expect('JSON.GET', first).equal('{"id":1}')
    env.expect('PEXPIRETIME', first).equal(deadline)
    env.expect('JSON.MSET', first, '$.id', '2', last, '$', '{"id":3}').ok()
    env.expect('JSON.GET', first).equal('{"id":2}')
    env.expect('JSON.GET', last).equal('{"id":3}')


def test_mset_validates_combined_changes(env):
    schema = ('{"maxProperties":2,"if":{"properties":{"country":{"const":"US"}}},'
              '"then":{"required":["zipCode"]}}')
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"country":"CA"}').ok()
        env.expect('JSON.MSET', key, '$.country', '"US"', key, '$.other', '1').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('{"country":"CA"}')
        env.expect('JSON.MSET', key, '$.a', '1', key, '$.b', '2').error().contains("Schema 'rule'")
        env.expect('JSON.MSET', key, '$.country', '"US"', key, '$.zipCode', '"10001"').ok()


def test_mset_repeated_keys_and_overlapping_paths(env):
    schema = '{"properties":{"a":{"properties":{"n":{"minimum":1}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{"n":1}}').ok()
        env.expect('JSON.MSET', key, '$.a.n', '0', key, '.a.n', '2').ok()
        env.expect('JSON.MSET', key, '$.a.n', '0', key, '$.a', '{"n":3}').ok()
        env.expect('JSON.MSET', key, '$.a', '{"n":0}', key, '$.a.n', '4').ok()
        env.expect('JSON.MSET', key, '$', '{"a":{"n":5}}', key, '$.a.n', '0').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('{"a":{"n":4}}')
        env.expect('JSON.MSET', key, '$.a.n', '0', key, '.', '{"a":{"n":6}}').ok()


def test_mset_preserves_policy_scope(env):
    for key in ('partial:{1}', 'strict:{1}'):
        env.expect('JSON.SET', key, '$', '{"age":-1,"name":"A"}').ok()
    partial, strict = _both_policies(env, '{"properties":{"age":{"minimum":0}}}')
    env.expect('JSON.MSET', partial, '$.name', '"B"', strict, '$.name', '"B"').error().contains("Schema 'rule'")
    env.expect('JSON.GET', partial, '$.name').equal('["A"]')
    env.expect('JSON.MSET', partial, '$.name', '"B"', strict, '$.age', '1').ok()


def test_mset_original_targets_and_duplicate_adds():
    env = Env(moduleArgs='json-auto-create-deep-paths no', noDefaultModuleArgs=True)
    for key in _both_policies(env, '{"properties":{"a":{"properties":{"x":{"maximum":2},"y":{"maximum":2}}}}}'):
        env.expect('JSON.SET', key, '$', '{"a":{"x":1}}').ok()
        env.expect('JSON.MSET', key, '$.a.x', '2', key, '$[?(@.x==1)].x', '3').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('{"a":{"x":1}}')
        env.expect('JSON.MSET', key, '$.a.y', '1', key, '$.a.y', '3').equal(None)
        env.expect('JSON.GET', key, '$.a.y').equal('[1]')


def test_mset_auto_create_sees_earlier_writes():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    for key in _both_policies(env, '{"properties":{"a":{"required":["x","y"],"properties":{"y":{"maximum":2}}}}}'):
        env.expect('JSON.MSET', key, '$.a.x', '1', key, '$.a.y', '2').ok()
        env.expect('JSON.MSET', key, '$.a.x', '2', key, '$[?(@.x==2)].y', '3').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key, '$.a.x').equal('[1]')
        env.expect('JSON.MSET', key, '$.a.x', '2', key, '$[?(@.x==1)].y', '3').equal(None)
        env.expect('JSON.MSET', key, '$', '{}', key, '$.a', '{"x":1}', key, '$.*.y', '3').error().contains("Schema 'rule'")
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'a': {'x': 2, 'y': 2}})
        env.expect('JSON.MSET', key, '$.a', '{}', key, '$.a.x', '2', key, '$.a.y', '1').ok()


def test_mset_original_index_after_parent_replacement():
    env = Env(moduleArgs='json-auto-create-deep-paths no', noDefaultModuleArgs=True)
    for key in _both_policies(env, '{"properties":{"a":{"items":{"minimum":1}}}}'):
        env.expect('JSON.SET', key, '$', '{"a":[1,2]}').ok()
        env.expect('JSON.MSET', key, '$.a', '[3,4]', key, '$.a[1]', '0').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('{"a":[1,2]}')
        env.expect('JSON.MSET', key, '$.a', '[3]', key, '$.a[1]', '0').equal(None)
        env.expect('JSON.GET', key).equal('{"a":[3]}')


def test_mset_auto_create_skips_failed_triplet():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    deep = '$' + '.child' * 200
    for key in _both_policies(env, '{"maxProperties":2}'):
        env.expect('JSON.SET', key, '$', '{}').ok()
        env.expect('JSON.MSET', key, '$.before', '1', key, deep, '0', key, '$.after', '2').equal(None)
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'before': 1, 'after': 2})


def test_mset_interleaved_keys_preserve_each_document_and_expiry(env):
    first, second = _both_policies(env, '{"properties":{"n":{"maximum":10}}}')
    keys = (first, 'free:{1}', second)
    for i, key in enumerate(keys):
        env.expect('JSON.SET', key, '$', '{"n":1}').ok()
        env.expect('EXPIRE', key, 600 + i).true()
    expiry = [env.cmd('PEXPIRETIME', key) for key in keys]
    env.expect('JSON.MSET', first, '$.n', '2', keys[1], '$.n', '3', second, '$.n', '4',
               first, '$.n', '11').error().contains("Schema 'rule'")
    for key, deadline in zip(keys, expiry):
        env.expect('JSON.GET', key).equal('{"n":1}')
        env.expect('PEXPIRETIME', key).equal(deadline)


def test_mset_different_schemas_on_the_same_slot(env):
    env.expect('JSON.SCHEMA.CREATE', 'low', '{"maximum":5}', 'PREFIX', 1, 'low:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'high', '{"minimum":6}', 'PREFIX', 1, 'high:').ok()
    a, b = 'low:{pair}', 'high:{pair}'
    env.expect('JSON.MSET', a, '$', '5', b, '$', '5').error().contains("Schema 'high'")
    env.expect('EXISTS', a, b).equal(0)
    env.expect('JSON.MSET', a, '$', '5', b, '$', '6').ok()
    env.expect('JSON.MSET', b, '$', '7', a, '$', '6').error().contains("Schema 'low'")
    env.expect('JSON.GET', a).equal('5')
    env.expect('JSON.GET', b).equal('6')


def test_mset_invalid_json_in_last_triplet_does_not_write_first_key(env):
    first, second = _both_policies(env, '{"type":"object"}')
    env.expect('JSON.SET', first, '$', '{"x":1}').ok()
    env.expect('JSON.MSET', first, '$.x', '2', second, '$', '{').error()
    env.expect('JSON.GET', first).equal('{"x":1}')
    env.expect('EXISTS', second).equal(0)
