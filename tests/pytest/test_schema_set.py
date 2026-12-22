from common import *


def test_schema_set_new_document(env):
    schema = '{"properties":{"age":{"minimum":18}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'user:vip:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.CREATE', 'vip', '{"required":["id"]}', 'PREFIX', 1,
               'user:vip:', 'POLICY', 'ALWAYS').ok()

    env.expect('JSON.SET', 'user:1', '$', '{"age":15}', 'XX').equal(None)
    env.expect('JSON.SET', 'user:1', '$', '{"age":15}', 'NX').error().contains(
        "Schema 'adult' failed at $['age']: 15 is less than the minimum of 18")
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


def test_schema_set_insert_unrelated_field(env):
    for key in ('user:1', 'admin:1'):
        env.expect('JSON.SET', key, '$', '{"age":15}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'adult', '{"properties":{"age":{"minimum":18}}}', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'admin:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SET', 'user:1', '$.name', '"Sam"').ok()
    env.expect('JSON.SET', 'admin:1', '$.name', '"Sam"').error().contains("failed at $['age']")
    env.expect('JSON.GET', 'admin:1').equal('{"age":15}')
