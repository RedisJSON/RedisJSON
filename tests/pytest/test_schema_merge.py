import json

from common import *


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def _reject(env, key, path, patch, location):
    before = env.cmd('JSON.GET', key)
    deadline = env.cmd('PEXPIRETIME', key)
    env.expect('JSON.MERGE', key, path, patch).error().contains(
        f"Schema 'rule' failed at {location}:")
    env.expect('JSON.GET', key).equal(before)
    env.expect('PEXPIRETIME', key).equal(deadline)


def test_merge_create_and_replace_root(env):
    for key in _both_policies(env, '{"type":"object","required":["id"]}'):
        _reject(env, key, '$', '{"other":1}', '$')
        env.expect('JSON.MERGE', key, '$', '{"id":1}').ok()
        for value in ('null', '[]', '3'):
            _reject(env, key, '$', value, '$')
        _reject(env, key, '.', '{"id":null,"extra":2}', '$')


def test_merge_policies_on_existing_fields(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '{"p":{"age":10,"name":"Sam"}}').ok()
    _both_policies(env, '{"properties":{"p":{"properties":{"age":{"minimum":18}}}}}')
    env.expect('JSON.MERGE', 'partial:1', '$', '{"p":{"name":"Tal"}}').ok()
    _reject(env, 'partial:1', '$.p', '{"age":11}', "$['p']['age']")
    _reject(env, 'strict:1', '$', '{"p":{"name":"Tal"}}', "$['p']['age']")
    env.expect('JSON.MERGE', 'strict:1', '.p', '{"name":"Tal","age":18}').ok()


def test_merge_final_field_counts_and_required(env):
    schema = '{"minProperties":2,"maxProperties":2,"properties":{"a":{"required":["id"]}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{"id":1},"b":2}').ok()
        _reject(env, key, '$', '{"b":null}', '$')
        _reject(env, key, '$', '{"c":3}', '$')
        _reject(env, key, '$', '{"b":null,"c":3,"a":{"id":null}}', "$['a']")
        env.expect('JSON.MERGE', key, '$', '{"c":3,"b":null,"missing":null,"a":{"id":4}}').ok()
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'a': {'id': 4}, 'c': 3})


def test_merge_conditional_uses_all_targets(env):
    schema = ('{"if":{"properties":{"a":{"required":["flag"]}}},'
              '"then":{"properties":{"b":{"required":["flag"]}}}}')
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{},"b":{}}').ok()
        _reject(env, key, '$.a', '{"flag":true}', "$['b']")
        env.expect('JSON.MERGE', key, '$["a","a","b"]', '{"flag":true}').ok()
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'a': {'flag': True}, 'b': {'flag': True}})


def test_merge_rejects_last_target_before_creations():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"properties":{"z":{"properties":{"p":{"properties":{"n":{"minimum":1}}}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{"p":{}},"b":{},"z":{"p":{}}}').ok()
        env.expect('EXPIRE', key, 600).true()
        _reject(env, key, '$["a","b","z"].p', '{"n":0}', "$['z']['p']['n']")
        env.expect('JSON.MERGE', key, '$["a","b","z"].p', '{"n":1}').ok()
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {k: {'p': {'n': 1}} for k in 'abz'})


def test_merge_nested_nulls_and_new_branches():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"properties":{"p":{"properties":{"child":{"required":["id"]}}}}}'
    for key in _both_policies(env, schema):
        _reject(env, key, '$.p.child', '{"n":1}', "$['p']['child']")
        env.expect('JSON.MERGE', key, '$.p.child', '{"id":null}').ok()
        _reject(env, key, '$.p', '{"child":{"id":null}}', "$['p']['child']")
        env.expect('JSON.SET', key, '$', '{"p":{}}').ok()
        _reject(env, key, '$', '{"p":{"child":{"id":null}}}', "$['p']['child']")
        env.expect('JSON.MERGE', key, '$.p.child', '{"id":null}').ok()
        env.expect('JSON.GET', key, '$.p.child').equal('[{"id":null}]')


def test_merge_overlapping_paths(env):
    schema = '{"properties":{"b":{"properties":{"b":{"properties":{"n":{"minimum":1}}}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"b":{"b":0}}').ok()
        _reject(env, key, '$..b', '{"n":0}', "$['b']['b']['n']")
        env.expect('JSON.MERGE', key, '$..b', '{"b":null,"n":0}').ok()
        env.expect('JSON.GET', key).equal('{"b":{"n":0}}')


def test_merge_scalar_to_object_and_array_replacement(env):
    schema = '{"properties":{"a":{"minItems":2,"required":["id"]}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":0}').ok()
        _reject(env, key, '$.a', '{"id":null}', "$['a']")
        env.expect('JSON.MERGE', key, '$.a', '{"id":1}').ok()
        _reject(env, key, '$', '{"a":[1]}', "$['a']")
        env.expect('JSON.MERGE', key, '$.a', '[1,2]').ok()
        env.expect('JSON.GET', key).equal('{"a":[1,2]}')


def test_merge_rejects_new_field_under_second_binding():
    env = Env(moduleArgs='json-auto-create-deep-paths no', noDefaultModuleArgs=True)
    env.expect('JSON.SCHEMA.CREATE', 'any', 'true', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'count', '{"maxProperties":1}', 'PREFIX', 1, 'user:vip:').ok()
    env.expect('JSON.SET', 'user:vip:1', '$', '{"a":1}').ok()
    env.expect('JSON.MERGE', 'user:vip:1', '$.b', '{"n":2}').error().contains("Schema 'count'")
    env.expect('JSON.GET', 'user:vip:1').equal('{"a":1}')


def test_merge_preserves_apply_error_after_validation():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    doc = '{"0":{"0":3},"other":{}}'
    # The first merge turns the next target into a packed array element.
    for key in _both_policies(env, '{"properties":{"0":{"minItems":2}}}'):
        env.expect('JSON.SET', key, '$', doc).ok()
        _reject(env, key, "$..['0']", '[1]', "$['0']")
        env.expect('JSON.MERGE', key, "$..['0']", '[1,2]').error().contains('bad object type')
        env.expect('JSON.GET', key).equal('{"0":[1,2],"other":{"0":[1,2]}}')


def test_merge_switches_conditional_branch_and_removes_old_field(env):
    schema = ('{"if":{"properties":{"country":{"const":"US"}}},'
              '"then":{"required":["zip"]},"else":{"required":["city"]}}')
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"country":"CA","city":"Toronto"}').ok()
        _reject(env, key, '$', '{"country":"US","city":null}', '$')
        env.expect('JSON.MERGE', key, '$', '{"country":"US","city":null,"zip":"10001"}').ok()
        _reject(env, key, '$', '{"country":"CA","zip":null}', '$')
        env.expect('JSON.MERGE', key, '$', '{"city":"Ottawa","zip":null,"country":"CA"}').ok()
        env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'country': 'CA', 'city': 'Ottawa'})


def test_merge_swap_fields_in_multiple_objects_with_exact_size(env):
    schema = '{"items":{"minProperties":2,"maxProperties":2,"required":["id"]}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '[{"id":1,"x":0},{"id":2,"y":1}]').ok()
        env.expect('EXPIRE', key, 600).true()
        _reject(env, key, '$[*]', '{"x":null,"z":3}', '$[1]')
        env.expect('JSON.MERGE', key, '$[*]', '{"z":3,"x":null,"y":null}').ok()
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), [{'id': 1, 'z': 3}, {'id': 2, 'z': 3}])


def test_merge_replaces_array_instead_of_appending(env):
    schema = '{"properties":{"a":{"items":{"minimum":1},"maxItems":2}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":[1,2],"keep":true}').ok()
        _reject(env, key, '$', '{"keep":null,"a":[2,0]}', "$['a'][1]")
        env.expect('JSON.MERGE', key, '$', '{"a":[3]}').ok()
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'a': [3], 'keep': True})


def test_merge_additional_properties_and_literal_keys(env):
    schema = '{"properties":{"a.b":{"additionalProperties":{"type":"integer"}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a.b":{"0":1}}').ok()
        _reject(env, key, '$["a.b"]', '{"0":null,"a/b~":false}', "$['a.b']['a/b~']")
        env.expect('JSON.MERGE', key, '$["a.b"]', '{"0":null,"a/b~":2}').ok()
        env.expect('JSON.GET', key).equal('{"a.b":{"a/b~":2}}')


def test_merge_duplicate_targets_do_not_double_count_new_fields(env):
    for key in _both_policies(env, '{"items":{"maxProperties":1}}'):
        env.expect('JSON.SET', key, '$', '[{},{}]').ok()
        env.expect('JSON.MERGE', key, '$[0,1,0]', '{"id":1}').ok()
        env.expect('JSON.GET', key).equal('[{"id":1},{"id":1}]')
        _reject(env, key, '$[0,0]', '{"other":1}', '$[0]')


def test_merge_rejects_invalid_new_branch_without_creating_key():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"properties":{"p":{"properties":{"q":{"additionalProperties":false}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.MERGE', key, '$.p.q', '{"bad":1}').error().contains("Schema 'rule'")
        env.expect('EXISTS', key).equal(0)
        env.expect('JSON.MERGE', key, '$.p.q', '{}').ok()
        env.expect('JSON.GET', key).equal('{"p":{"q":{}}}')
