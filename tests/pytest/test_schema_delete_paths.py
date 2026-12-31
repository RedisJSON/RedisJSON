from common import *


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def _reject(env, key, path, parent, command='JSON.DEL'):
    before = env.cmd('JSON.GET', key)
    deadline = env.cmd('PEXPIRETIME', key)
    env.expect(command, key, path).error().contains(f"Schema 'rule' failed at {parent}:")
    env.expect('JSON.GET', key).equal(before)
    env.expect('PEXPIRETIME', key).equal(deadline)


def test_delete_required_field_and_forget_alias(env):
    for key in _both_policies(env, '{"required":["id"]}'):
        env.expect('JSON.SET', key, '$', '{"id":1,"note":null}').ok()
        env.expect('EXPIRE', key, 600).true()
        _reject(env, key, '$.id', '$')
        _reject(env, key, '.id', '$', 'JSON.FORGET')
        env.expect('JSON.FORGET', key, '.note').equal(1)
        _reject(env, key, '$.id', '$')
        env.expect('JSON.GET', key).equal('{"id":1}')


def test_delete_whole_key_and_missing_paths(env):
    for key in _both_policies(env, '{"required":["id"]}'):
        for args in ((), ('$',), ('.',)):
            env.expect('JSON.SET', key, '$', '{"id":1}').ok()
            env.expect('JSON.DEL', key, '$.missing').equal(0)
            env.expect('JSON.DEL', key, *args).equal(1)
            env.expect('EXISTS', key).equal(0)
            env.expect('JSON.DEL', key, '$.id').equal(0)


def test_delete_counts_distinct_fields_per_parent(env):
    schema = '{"properties":{"a":{"minProperties":1},"b":{"minProperties":2}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{"x":1,"y":2},"b":{"x":1,"y":2}}').ok()
        env.expect('EXPIRE', key, 600).true()
        _reject(env, key, '$.*.x', "$['b']")
        _reject(env, key, '$.a.*', "$['a']")
        env.expect('JSON.DEL', key, '$.a["x","x"]').equal(1)
        env.expect('JSON.GET', key, '$.a').equal('[{"y":2}]')


def test_delete_multiple_array_indices(env):
    for key in _both_policies(env, '{"properties":{"a":{"minItems":2}}}'):
        env.expect('JSON.SET', key, '$', '{"a":[0,1,2,3]}').ok()
        _reject(env, key, '$.a[?(@ >= 1)]', "$['a']")
        env.expect('JSON.DEL', key, '$.a[0,2,0]').equal(2)
        env.expect('JSON.GET', key).equal('{"a":[1,3]}')
        _reject(env, key, '$.a[-1]', "$['a']")


def test_delete_conditional_checks_final_state(env):
    schema = '{"if":{"required":["country"]},"then":{"required":["zip"]}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"country":"US","zip":"10001","name":"Sam"}').ok()
        _reject(env, key, '$.zip', '$')
        env.expect('JSON.DEL', key, '$["zip","country"]').equal(2)
        env.expect('JSON.GET', key).equal('{"name":"Sam"}')


def test_delete_prunes_nested_matches(env):
    schema = '{"properties":{"x":{"required":["x"]}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"x":{"x":1},"keep":0}').ok()
        _reject(env, key, '$.x.x', "$['x']")
        env.expect('JSON.DEL', key, '$..x').equal(1)
        env.expect('JSON.GET', key).equal('{"keep":0}')


def test_delete_unrelated_existing_violation(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '{"old":0,"note":1}').ok()
    _both_policies(env, '{"properties":{"old":{"minimum":1}}}')
    env.expect('JSON.DEL', 'strict:1', '$.absent').equal(0)
    _reject(env, 'strict:1', '$.note', "$['old']")
    env.expect('JSON.DEL', 'partial:1', '$.note').equal(1)
    env.expect('JSON.DEL', 'strict:1', '$.old').equal(1)


def test_delete_reports_shifted_array_error_path(env):
    key = 'strict:1'
    env.expect('JSON.SET', key, '$', '[{},{"child":{"age":0}}]').ok()
    schema = '{"items":{"properties":{"child":{"properties":{"age":{"minimum":1}}}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    _reject(env, key, '$[0]', "$[0]['child']['age']")
    env.expect('JSON.DEL', key, '$[1]').equal(1)


def test_delete_multiple_arrays_and_packed_numbers(env):
    schema = '{"items":{"minItems":2}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '[[1,2,3],[4,5]]', 'FPHA', 'FP32').ok()
        _reject(env, key, '$[*][0]', '$[1]')
        env.expect('JSON.DEL', key, '$[0][-1]').equal(1)
        _reject(env, key, '$[0][0]', '$[0]')


def test_delete_distinct_numeric_object_keys(env):
    schema = '{"properties":{"01":{"required":["x"]}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"1":{"x":1},"01":{"x":2}}').ok()
        _reject(env, key, '$["1","01","1"].x', "$['01']")
        env.expect('JSON.DEL', key, '$["1","1"].x').equal(1)
        env.expect('JSON.GET', key, '$["01"].x').equal('[2]')
