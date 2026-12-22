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
