from common import *


def test_schema_set_new_document(env):
    schema = '{"properties":{"age":{"minimum":18}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'user:vip:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.CREATE', 'vip', '{"required":["id"]}', 'PREFIX', 1,
               'user:vip:', 'POLICY', 'ALWAYS').ok()

    env.expect('JSON.SET', 'user:1', '$', '{"age":15}', 'XX').equal(None)
    env.expect('JSON.SET', 'user:1', '$', '{"age":15}', 'NX').error().contains(
        "Schema 'adult' failed at $['age']: value is less than the minimum of 18")
    env.expect('EXISTS', 'user:1').equal(0)
    env.expect('JSON.SET', 'user:1', '$', '{"age":18}', 'NX').ok()
    env.expect('JSON.SET', 'user:vip:1', '$', '{"age":18}').error().contains("Schema 'vip' failed at $:")
    env.expect('EXISTS', 'user:vip:1').equal(0)
    env.expect('JSON.SET', 'user:vip:1', '$', '{"age":18,"id":1}').ok()
    env.expect('JSON.SET', 'other:1', '$', '{"age":15}').ok()


def test_schema_set_new_document_deep_path():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"type":"object","properties":{"age":{"minimum":18}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SET', 'user:1', '$.age', '15').error().contains("Schema 'adult' failed at $['age']")
    env.expect('EXISTS', 'user:1').equal(0)
    env.expect('JSON.SET', 'user:1', '$.age', '18').ok()
    env.expect('JSON.GET', 'user:1').equal('{"age":18}')


def test_schema_set_root_replacement(env):
    schema = '{"properties":{"age":{"minimum":18}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'admin:', 'POLICY', 'ALWAYS').ok()

    for key in ('user:1', 'admin:1'):
        env.expect('JSON.SET', key, '$', '{"age":21}').ok()
        env.expect('EXPIRE', key, 600).true()
        deadline = env.cmd('PEXPIRETIME', key)

        env.expect('JSON.SET', key, '$', '{"age":15}', 'NX').equal(None)
        for path, options in [('$', ()), ('.', ('XX',))]:
            env.expect('JSON.SET', key, path, '{"age":15}', *options).error().contains(
                "Schema 'adult' failed at $['age']")
            env.expect('JSON.GET', key).equal('{"age":21}')
            env.expect('PEXPIRETIME', key).equal(deadline)

        env.expect('JSON.SET', key, '$', '{"age":18}', 'XX').ok()
        env.expect('JSON.GET', key).equal('{"age":18}')


def test_schema_set_replace_field_policies(env):
    for key in ('user:1', 'user:vip:1'):
        env.expect('JSON.SET', key, '$', '{"age":15,"name":"Sam","note":0}').ok()
    schema = '{"properties":{"age":{"minimum":18},"name":{"type":"string"}}}'
    env.expect('JSON.SCHEMA.CREATE', 'profile', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'profile', 'PREFIX', 1, 'user:vip:', 'POLICY', 'ALWAYS').ok()

    env.expect('JSON.SET', 'user:1', '$.name', '"Tal"').ok()
    env.expect('JSON.SET', 'user:1', '$.note', '1').ok()
    env.expect('JSON.SET', 'user:1', '$.age', '12', 'NX').equal(None)
    env.expect('JSON.SET', 'user:1', '$.age', '12', 'XX').error().contains("profile' failed at $['age']")
    env.expect('JSON.GET', 'user:1', '.age').equal('15')

    key = 'user:vip:1'
    env.expect('EXPIRE', key, 600).true()
    deadline = env.cmd('PEXPIRETIME', key)
    env.expect('JSON.SET', key, '$.name', '"Tal"').error().contains("profile' failed at $['age']")
    env.expect('JSON.GET', key, '.name').equal('"Sam"')
    env.expect('PEXPIRETIME', key).equal(deadline)
    env.expect('JSON.SET', key, '.age', '19', 'XX').ok()
    env.expect('JSON.SET', key, '$.name', '"Tal"').ok()


def test_schema_set_replace_affected_ancestor(env):
    schema = '{"properties":{"address":{"if":{"properties":{"country":{"const":"US"}}},"then":{"required":["zipCode"]}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'shipping', schema, 'PREFIX', 1, 'order:').ok()
    env.expect('JSON.SET', 'order:1', '$', '{"address":{"country":"IL"}}').ok()
    env.expect('JSON.SET', 'order:1', '$.address.country', '"US"').error().contains(
        "shipping' failed at $['address']: \"zipCode\" is a required property")
    env.expect('JSON.GET', 'order:1', '.address.country').equal('"IL"')
    env.expect('JSON.SET', 'order:1', '$.address.country', '"CA"').ok()


def test_schema_set_replace_subtree(env):
    schema = '{"properties":{"0":{"properties":{"a/b":{"items":{"minimum":1}}}}}}'
    for policy in ('ALWAYS', 'MODIFIED_ONLY'):
        key = policy + ':1'
        env.expect('JSON.SCHEMA.CREATE', policy, schema, 'PREFIX', 1, policy + ':', 'POLICY', policy).ok()
        env.expect('JSON.SET', key, '$', '{"0":null}').ok()
        env.expect('JSON.SET', key, '$["0"]', '{"a/b":[2,0]}').error().contains("$['0']['a/b'][1]")
        env.expect('JSON.GET', key).equal('{"0":null}')
        env.expect('JSON.SET', key, '$["0"]', '{"a/b":[2,1]}').ok()


def _check_field_insert(env):
    schema = '{"properties":{"profile":{"properties":{"name":true,"age":{"minimum":18},"city":true},"additionalProperties":false,"maxProperties":2}}}'
    for policy in ('ALWAYS', 'MODIFIED_ONLY'):
        key = policy + ':1'
        env.expect('JSON.SCHEMA.CREATE', policy, schema, 'PREFIX', 1, policy + ':', 'POLICY', policy).ok()
        env.expect('JSON.SET', key, '$', '{"profile":{"name":"Sam"}}').ok()
        env.expect('EXPIRE', key, 600).true()
        deadline = env.cmd('PEXPIRETIME', key)

        env.expect('JSON.SET', key, '$.profile.age', '15', 'XX').equal(None)
        env.expect('JSON.SET', key, '$.profile.age', '15', 'NX').error().contains("$['profile']['age']")
        env.expect('JSON.SET', key, '$.profile.extra', '1').error()
        env.expect('JSON.GET', key).equal('{"profile":{"name":"Sam"}}')
        env.expect('JSON.SET', key, '.profile.age', '18', 'NX').ok()
        env.expect('JSON.SET', key, '$.profile.age', '15', 'NX').equal(None)
        env.expect('JSON.SET', key, '$.profile.city', '"Paris"').error().contains("failed at $['profile']:")
        env.expect('JSON.GET', key).equal('{"profile":{"name":"Sam","age":18}}')
        env.expect('PEXPIRETIME', key).equal(deadline)


def test_schema_set_insert_field(env):
    _check_field_insert(env)


def test_schema_set_insert_field_auto_create():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    _check_field_insert(env)


def test_schema_set_counts_distinct_new_fields_per_parent():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"properties":{"a":{"maxProperties":1}}}'
    for policy in ('ALWAYS', 'MODIFIED_ONLY'):
        key = policy + ':siblings'
        env.expect('JSON.SCHEMA.CREATE', policy, schema, 'PREFIX', 1, policy + ':', 'POLICY', policy).ok()
        env.expect('JSON.SET', key, '$', '{"a":{}}').ok()
        # The recursive matches add both a.b and a.a.b under the existing a.
        env.expect('JSON.SET', key, '$..a.b', '5').error().contains("failed at $['a']:")
        env.expect('JSON.GET', key).equal('{"a":{}}')
        # Both matches share the same new field a.a.
        env.expect('JSON.SET', key, '$..a.a.b', '5').ok()
        env.expect('JSON.OBJLEN', key, '$.a').equal([1])


def test_schema_set_insert_unrelated_field(env):
    for key in ('user:1', 'admin:1'):
        env.expect('JSON.SET', key, '$', '{"age":15}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'adult', '{"properties":{"age":{"minimum":18}}}', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'admin:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SET', 'user:1', '$.name', '"Sam"').ok()
    env.expect('JSON.SET', 'admin:1', '$.name', '"Sam"').error().contains("failed at $['age']")
    env.expect('JSON.GET', 'admin:1').equal('{"age":15}')


def test_schema_set_multiple_replacements_always(env):
    key = 'user:vip:1'
    original = '{"user":{"age":21},"admin":{"age":30}}'
    env.expect('JSON.SET', key, '$', original).ok()
    env.expect('EXPIRE', key, 600).true()
    deadline = env.cmd('PEXPIRETIME', key)

    # The first schema accepts 20, but the second requires admin.age >= 21.
    user = '{"properties":{"user":{"properties":{"age":{"minimum":18}}}}}'
    admin = '{"properties":{"admin":{"properties":{"age":{"minimum":21}}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'user', user, 'PREFIX', 1, 'user:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.CREATE', 'admin', admin, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'admin', 'PREFIX', 2, 'user:v', 'user:vip:', 'POLICY', 'ALWAYS').ok()

    env.expect('JSON.SET', key, '$..age', '20', 'XX').error().contains("Schema 'admin' failed at $['admin']['age']")
    env.expect('JSON.GET', key).equal(original)
    env.expect('PEXPIRETIME', key).equal(deadline)
    env.expect('JSON.SET', key, '$..age', '25').ok()
    env.expect('JSON.GET', key, '$..age').equal('[25,25]')


def test_schema_set_multiple_replacements_final_state(env):
    # Neither intermediate document is valid. The two replacements must be checked together.
    schema = '{"enum":[{"a":1,"b":1},{"a":2,"b":2}]}'
    env.expect('JSON.SCHEMA.CREATE', 'pair', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'pair', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    for key in ('strict:1', 'partial:1'):
        env.expect('JSON.SET', key, '$', '{"a":1,"b":1}').ok()
        env.expect('JSON.SET', key, '$.*', '2').ok()
        env.expect('JSON.SET', key, '$.*', '3').error().contains("Schema 'pair' failed at $:")
        env.expect('JSON.GET', key).equal('{"a":2,"b":2}')


def test_schema_set_multiple_replacements_unrelated_violation(env):
    schema = '{"properties":{"old":{"minimum":1}}}'
    for key in ('strict:1', 'partial:1'):
        env.expect('JSON.SET', key, '$', '{"old":0,"a":1,"b":1}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'legacy', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'legacy', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SET', 'strict:1', '$["a","b"]', '2').error().contains("failed at $['old']")
    env.expect('JSON.SET', 'partial:1', '$["a","b"]', '2').ok()


def test_schema_set_multiple_replacements_modified_only(env):
    key = 'user:1'
    original = '{"a":{"age":10},"b":{"age":25},"old":0}'
    env.expect('JSON.SET', key, '$', original).ok()
    schema = '{"properties":{"b":{"properties":{"age":{"minimum":18}}},"old":{"minimum":1}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('EXPIRE', key, 600).true()
    deadline = env.cmd('PEXPIRETIME', key)

    # The unregulated first match must not hide a later violation.
    env.expect('JSON.SET', key, '$..age', '15').error().contains("Schema 'adult' failed at $['b']['age']")
    env.expect('JSON.GET', key).equal(original)
    env.expect('PEXPIRETIME', key).equal(deadline)
    env.expect('JSON.SET', key, '$..age', '20').ok()
    env.expect('JSON.GET', key, '$..age').equal('[20,20]')


def test_schema_set_multiple_replacements_shared_condition(env):
    # Each change alone would be valid, but setting both flags must fail.
    schema = '{"properties":{"flags":{"if":{"properties":{"a":{"const":true}}},"then":{"properties":{"b":{"const":false}}}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'flags', schema, 'PREFIX', 1, 'item:').ok()
    original = '{"flags":{"a":false,"b":false}}'
    env.expect('JSON.SET', 'item:1', '$', original).ok()
    env.expect('JSON.SET', 'item:1', '$.flags.*', 'true').error().contains("failed at $['flags']['b']")
    env.expect('JSON.GET', 'item:1').equal(original)


def test_schema_set_mixed_targets():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    original = '[{"p":{"x":1}},{"p":{}},{}]'
    expected = '[{"p":{"x":2}},{"p":{"x":2}},{"p":{"x":2}}]'
    for policy in ('ALWAYS', 'MODIFIED_ONLY'):
        key = policy + ':mixed'
        env.expect('JSON.SET', key, '$', original).ok()
        # Only the final state satisfies the rule, including the new branch.
        env.expect('JSON.SCHEMA.CREATE', policy, '{"const":' + expected + '}',
                   'PREFIX', 1, policy + ':', 'POLICY', policy).ok()
        env.expect('JSON.SET', key, '$[*].p.x', '3').error().contains('failed at $:')
        env.expect('JSON.GET', key).equal(original)
        env.expect('JSON.SET', key, '$[*].p.x', '2').ok()
        env.expect('JSON.GET', key).equal(expected)


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def _reject_set(env, key, path, value, error_path, *options):
    before = env.cmd('JSON.GET', key)
    deadline = env.cmd('PEXPIRETIME', key)
    env.expect('JSON.SET', key, path, value, *options).error().contains(
        f"Schema 'rule' failed at {error_path}:")
    env.expect('JSON.GET', key).equal(before)
    env.expect('PEXPIRETIME', key).equal(deadline)


def test_schema_set_root_json_types(env):
    for key in _both_policies(env, '{"type":["integer","null"]}'):
        env.expect('JSON.SET', key, '.', 'false', 'NX').error().contains("Schema 'rule' failed at $:")
        env.expect('EXISTS', key).equal(0)
        env.expect('JSON.SET', key, '.', 'null', 'NX').ok()
        for value in ('true', '"7"', '1.5', '{}', '[]'):
            _reject_set(env, key, '$', value, '$', 'XX')
        env.expect('JSON.SET', key, '$', '7', 'FORMAT', 'JSON', 'XX').ok()
        env.expect('JSON.GET', key).equal('7')


def test_schema_set_nested_scalar_constraints(env):
    schema = '''{"properties":{
        "score":{"exclusiveMinimum":0,"maximum":10,"multipleOf":2},
        "name":{"minLength":2,"maxLength":3},
        "active":{"type":"boolean"},
        "state":{"enum":["open","closed",null]}
    }}'''
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{}').ok()
        for field, valid, invalid in (
            ('score', '10', ('0', '3', '12')),
            ('name', '"אב"', ('"א"', '"abcd"')),
            ('active', 'false', ('0', 'null')),
            ('state', 'null', ('"unknown"', 'false')),
        ):
            path = '$.' + field
            env.expect('JSON.SET', key, path, valid, 'NX').ok()
            for value in invalid:
                _reject_set(env, key, path, value, f"$['{field}']", 'XX')


def test_schema_set_array_replacement_and_item_limits(env):
    schema = '{"properties":{"a":{"minItems":1,"maxItems":3,"items":{"minimum":0}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":[1,2]}').ok()
        for value in ('[]', '[1,2,3,4]'):
            _reject_set(env, key, '$.a', value, "$['a']")
        _reject_set(env, key, '$.a', '[1,-1]', "$['a'][1]")
        env.expect('JSON.SET', key, '.a', '[0,1,2]').ok()
        _reject_set(env, key, '$.a[-1]', '-1', "$['a'][2]")
        env.expect('JSON.SET', key, '.a[0]', '3', 'XX').ok()
        env.expect('JSON.GET', key).equal('{"a":[3,1,2]}')


def test_schema_set_array_selectors(env):
    schema = '{"items":{"properties":{"age":{"minimum":18}}}}'
    original = '[{"age":18},{"age":19},{"age":20}]'
    for key in _both_policies(env, schema):
        for selector, expected in (
            ('[*]', '[25,25,25]'),
            ('[0:3:2]', '[25,19,25]'),
            ('[2,0]', '[25,19,25]'),
            ('[?(@.age >= 19)]', '[18,25,25]'),
        ):
            env.expect('JSON.SET', key, '$', original).ok()
            path = '$' + selector + '.age'
            env.expect('JSON.SET', key, path, '17').error().contains("['age']:")
            env.expect('JSON.GET', key).equal(original)
            env.expect('JSON.SET', key, path, '25', 'XX').ok()
            env.expect('JSON.GET', key, '$[*].age').equal(expected)


def test_schema_set_packed_numeric_array(env):
    for key in _both_policies(env, '{"items":{"type":"number","minimum":0}}'):
        for precision in ('FP16', 'BF16', 'FP32', 'FP64'):
            env.expect('JSON.SET', key, '$', '[1.5,2.5]', 'FPHA', precision).ok()
            _reject_set(env, key, '$[1]', '-1', '$[1]')
            env.expect('JSON.SET', key, '$[1]', '3.5').ok()
            env.expect('JSON.GET', key, '$[1]').equal('[3.5]')


def test_schema_set_distinct_numeric_field_names(env):
    # More than four edits, with distinct object keys that parse as the same number.
    schema = '{"properties":{"01":{"properties":{"x":{"minimum":5}}}}}'
    original = '{"1":{"x":1},"01":{"x":5},"2":{"x":2},"10":{"x":3},"001":{"x":4}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', original).ok()
        env.expect('EXPIRE', key, 600).true()
        _reject_set(env, key, '$.*.x', '4', "$['01']['x']")
        env.expect('JSON.SET', key, '$.*.x', '6').ok()
        env.expect('JSON.GET', key, '$.*.x').equal('[6,6,6,6,6]')


def test_schema_set_literal_field_names(env):
    schema = '{"properties":{"a.b":{"properties":{"a/b~c":{"type":"integer"}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a.b":{}}').ok()
        path = '$["a.b"]["a/b~c"]'
        _reject_set(env, key, path, 'true', "$['a.b']['a/b~c']", 'NX')
        env.expect('JSON.SET', key, path, '1').ok()
        _reject_set(env, key, path, 'null', "$['a.b']['a/b~c']", 'XX')


def test_schema_set_recursive_ref(env):
    schema = '''{"$defs":{"node":{"properties":{
        "age":{"minimum":18},"child":{"$ref":"#/$defs/node"}
    }}},"$ref":"#/$defs/node"}'''
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"age":20,"child":{"child":{}}}').ok()
        _reject_set(env, key, '$.child.child.age', '17', "$['child']['child']['age']")
        env.expect('JSON.SET', key, '$.child.child.age', '18').ok()
        _reject_set(env, key, '$.child.child.age', '16', "$['child']['child']['age']")
        env.expect('JSON.SET', key, '$..age', '21').ok()
        env.expect('JSON.GET', key, '$..age').equal('[21,21]')


def test_schema_set_conditional_is_scoped_to_each_parent(env):
    schema = """{"items":{
        "if":{"required":["strict"]},
        "then":{"properties":{"items":{"items":{"properties":{"v":{"maximum":1}}}}}}
    }}"""
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'doc:').ok()
    doc = '[{"items":[{"v":0},{"v":0}]},{"strict":true,"items":[{"v":0},{"v":0}]}]'
    env.expect('JSON.SET', 'doc:1', '$', doc).ok()
    path = '$[*].items[*].v'
    env.expect('JSON.SET', 'doc:1', path, '1').ok()
    env.expect('JSON.GET', 'doc:1', path).equal('[1,1,1,1]')
    # The second parent has the same schema but selects a different branch.
    _reject_set(env, 'doc:1', path, '2', "$[1]['items'][0]['v']")


def test_schema_set_conditional_switches_branches(env):
    schema = '''{"if":{"properties":{"country":{"const":"US"}}},
        "then":{"required":["zip"]},"else":{"required":["city"]}}'''
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"country":"IL","city":"Haifa"}').ok()
        _reject_set(env, key, '$.country', '"US"', '$')
        env.expect('JSON.SET', key, '$.zip', '"10001"').ok()
        env.expect('JSON.SET', key, '$.country', '"US"').ok()
        env.expect('JSON.SET', key, '$', '{"country":"US","zip":"10001"}').ok()
        _reject_set(env, key, '$.country', '"IL"', '$')
        env.expect('JSON.SET', key, '$.city', '"Haifa"').ok()
        env.expect('JSON.SET', key, '$.country', '"IL"').ok()


def test_schema_set_deep_creation_checks_new_ancestor():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"properties":{"profile":{"required":["id"],"properties":{"id":{"minimum":1}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$.profile.name', '"Sam"', 'NX').error().contains(
            "Schema 'rule' failed at $['profile']:")
        env.expect('EXISTS', key).equal(0)
        env.expect('JSON.SET', key, '$', '{}').ok()
        _reject_set(env, key, '$.profile.address.city', '"Haifa"', "$['profile']")
        _reject_set(env, key, '$.profile.id', '0', "$['profile']['id']")
        env.expect('JSON.SET', key, '$.profile.id', '1', 'NX').ok()
        env.expect('JSON.GET', key).equal('{"profile":{"id":1}}')


def test_schema_set_mixed_nx_and_xx_validate_only_written_targets():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '''{"properties":{
        "a":{"properties":{"x":{"maximum":5}}},
        "b":{"properties":{"x":{"minimum":10}}}
    }}'''
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{"x":1},"b":{}}').ok()
        _reject_set(env, key, '$.*.x', '2', "$['b']['x']")
        _reject_set(env, key, '$.*.x', '9', "$['b']['x']", 'NX')
        _reject_set(env, key, '$.*.x', '10', "$['a']['x']", 'XX')
        env.expect('JSON.SET', key, '$.*.x', '5', 'XX').ok()
        env.expect('JSON.GET', key).equal('{"a":{"x":5},"b":{}}')
        env.expect('JSON.SET', key, '$.*.x', '10', 'NX').ok()
        env.expect('JSON.SET', key, '$.*.x', '99', 'NX').equal(None)
        env.expect('JSON.GET', key).equal('{"a":{"x":5},"b":{"x":10}}')


def test_schema_set_filtered_deep_inserts_are_atomic():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '''{"items":{"properties":{"p":{"properties":{"n":{"minimum":1}}}}}}'''
    original = '[{"on":true},{"on":false},{"on":true,"p":{}}]'
    path = '$[?(@.on==true)].p.n'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', original).ok()
        env.expect('EXPIRE', key, 600).true()
        _reject_set(env, key, path, '0', "$[0]['p']['n']")
        env.expect('JSON.SET', key, path, '1').ok()
        env.expect('JSON.GET', key).equal(
            '[{"on":true,"p":{"n":1}},{"on":false},{"on":true,"p":{"n":1}}]')


def test_schema_set_insert_counts_are_local_to_each_parent():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"items":{"maxProperties":2}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '[{},{"a":1},{"a":1,"b":2}]').ok()
        _reject_set(env, key, '$[*].x', '1', '$[2]')
        env.expect('JSON.SET', key, '$[0:2].x', '1').ok()
        env.expect('JSON.GET', key).equal('[{"x":1},{"a":1,"x":1},{"a":1,"b":2}]')


def test_schema_set_mixed_condition_sees_new_and_existing_fields():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    # The conditional must see the inserted field and the replacement together.
    schema = '''{"if":{"properties":{"a":{"properties":{"flag":{"const":true}}}}},
        "then":{"properties":{"b":{"required":["flag"],"properties":{"flag":{"const":true}}}}}}'''
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{"flag":false},"b":{}}').ok()
        _reject_set(env, key, '$.a.flag', 'true', "$['b']")
        env.expect('JSON.SET', key, '$.*.flag', 'true').ok()
        env.expect('JSON.GET', key).equal('{"a":{"flag":true},"b":{"flag":true}}')
        _reject_set(env, key, '$.b.flag', 'false', "$['b']['flag']")


def test_schema_set_noop_skips_invalid_existing_document(env):
    key = 'strict:1'
    env.expect('JSON.SET', key, '$', '{"age":10}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'rule', '{"properties":{"age":{"minimum":18}}}',
               'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SET', key, '$.age', '1', 'NX').equal(None)
    env.expect('JSON.SET', key, '$.name', '"Sam"', 'XX').equal(None)
    env.expect('JSON.GET', key).equal('{"age":10}')
    _reject_set(env, key, '$.name', '"Sam"', "$['age']", 'NX')
    env.expect('JSON.SET', key, '$.age', '18', 'XX').ok()


def test_schema_set_rebind_and_unbind_take_effect_immediately(env):
    key = 'user:vip:1'
    env.expect('JSON.SET', key, '$', '{"age":10,"x":1}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'rule', '{"properties":{"age":{"minimum":18}}}',
               'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'user:vip:', 'POLICY', 'ALWAYS').ok()
    _reject_set(env, key, '$.x', '2', "$['age']")
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'user:vip:').ok()
    env.expect('JSON.SET', key, '$.x', '2').ok()
    env.expect('JSON.SCHEMA.UNBIND', 'rule', 'PREFIX', 1, 'user:vip:').equal(1)
    _reject_set(env, key, '$.age', '12', "$['age']")
    env.expect('JSON.SCHEMA.UNBIND', 'rule', 'PREFIX', 1, 'user:').equal(1)
    env.expect('JSON.SET', key, '$.age', '12').ok()


def test_schema_set_binary_prefix_is_exact(env):
    env.expect('JSON.SCHEMA.CREATE', 'rule', '{"type":"integer"}', 'PREFIX', 1, b'u\x00\xff').ok()
    env.expect('JSON.SET', b'u\x00\xfe', '$', 'false').ok()
    env.expect('JSON.SET', b'u\x00\xff1', '$', '1').ok()
    _reject_set(env, b'u\x00\xff1', '$', 'false', '$')


def test_schema_set_database_isolation(env):
    env.skipOnCluster()
    key = 'item:1'
    env.expect('JSON.SCHEMA.CREATE', 'rule', '{"type":"integer"}', 'PREFIX', 1, 'item:').ok()
    env.expect('JSON.SET', key, '$', '1').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.CREATE', 'rule', '{"type":"boolean"}', 'PREFIX', 1, 'item:').ok()
        env.expect('JSON.SET', key, '$', 'true').ok()
        _reject_set(env, key, '$', '1', '$')
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.GET', key).equal('1')
    _reject_set(env, key, '$', 'true', '$')


def test_schema_set_bson_validates_decoded_value(env):
    # JSON.SET uses the first value in the BSON document.
    one = bytes.fromhex('0c0000001061000100000000')
    two = bytes.fromhex('0c0000001061000200000000')
    for key in _both_policies(env, '{"minimum":2,"properties":{"x":{"minimum":2}}}'):
        env.expect('JSON.SET', key, '$', one, 'FORMAT', 'BSON').error().contains("Schema 'rule' failed at $:")
        env.expect('EXISTS', key).equal(0)
        env.expect('JSON.SET', key, '$', two, 'FORMAT', 'BSON').ok()
        env.expect('JSON.GET', key).equal('2')
        env.expect('JSON.SET', key, '$', '{}').ok()
        _reject_set(env, key, '$.x', one, "$['x']", 'FORMAT', 'BSON')
        env.expect('JSON.SET', key, '$.x', two, 'FORMAT', 'BSON').ok()
        env.expect('JSON.GET', key).equal('{"x":2}')


def test_schema_set_command_errors_preserve_document(env):
    for key in _both_policies(env, '{"type":"object"}'):
        env.expect('JSON.SET', key, '$', '{"x":1}').ok()
        env.expect('EXPIRE', key, 600).true()
        deadline = env.cmd('PEXPIRETIME', key)
        for args in (('$.x', '{'), ('$[', '1'), ('$', '1', 'NX', 'XX'), ('$', '1', 'FORMAT', 'bad')):
            env.expect('JSON.SET', key, *args).error()
            env.expect('JSON.GET', key).equal('{"x":1}')
            env.expect('PEXPIRETIME', key).equal(deadline)
        _reject_set(env, key, '$', '1', '$')


def test_schema_set_wrong_type_preserves_string(env):
    for key in _both_policies(env, 'false'):
        env.expect('SET', key, 'existing').true()
        env.expect('JSON.SET', key, '$', '{}').error().contains('Existing key has wrong Redis type')
        env.expect('GET', key).equal('existing')


def test_schema_set_each_matching_schema_can_reject(env):
    env.expect('JSON.SCHEMA.CREATE', 'floor', '{"properties":{"x":{"minimum":1}}}',
               'PREFIX', 1, 'item:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'cap', '{"properties":{"x":{"maximum":5}}}',
               'PREFIX', 1, 'item:special:', 'POLICY', 'ALWAYS').ok()
    key = 'item:special:1'
    env.expect('JSON.SET', key, '$', '{}').ok()
    for value, name in (('0', 'floor'), ('6', 'cap')):
        env.expect('JSON.SET', key, '$.x', value, 'NX').error().contains(f"Schema '{name}' failed at $['x']")
        env.expect('JSON.GET', key).equal('{}')
    env.expect('JSON.SET', key, '$.x', '5', 'NX').ok()
    env.expect('JSON.SET', 'item:regular:1', '$', '{"x":6}').ok()


def test_schema_set_limits_entire_error(env):
    name = 'schema' * 90
    env.expect('JSON.SCHEMA.CREATE', name, '{"minimum":1}', 'PREFIX', 1, 'doc:').ok()
    env.expect('JSON.SET', 'doc:1', '$', '0').error().contains(
        ("Schema '" + name)[:505] + '...')
    env.expect('EXISTS', 'doc:1').equal(0)
