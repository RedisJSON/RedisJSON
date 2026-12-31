from common import *


def test_schema_del_preserves_documents_and_other_schemas(env):
    env.expect('JSON.SET', 'user:1', '$', '{"age":21}').ok()
    env.expect('EXPIRE', 'user:1', 600).true()
    env.expect('JSON.SCHEMA.CREATE', 'account', 'true', 'PREFIX', 2, 'user:', 'admin:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'other', '{"type":"object"}', 'PREFIX', 1, 'user:').ok()

    env.expect('JSON.SCHEMA.DEL', 'account').ok()
    env.expect('JSON.SCHEMA.GET', 'account').equal(None)
    env.expect('JSON.SCHEMA.GET', 'other').equal('{"type":"object"}')
    env.expect('JSON.GET', 'user:1').equal('{"age":21}')
    env.assertGreater(env.cmd('TTL', 'user:1'), 0)
    env.expect('JSON.SCHEMA.DEL', 'account').error().contains('Schema not found')
    env.expect('JSON.SCHEMA.CREATE', 'account', 'false').ok()
    env.expect('JSON.SCHEMA.DEL', 'account').ok()


def test_schema_del_arity(env):
    env.expect('JSON.SCHEMA.CREATE', 'keep', 'true').ok()
    env.expect('JSON.SCHEMA.DEL').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.DEL', 'keep', 'extra').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.GET', 'keep').equal('true')


def test_schema_del_database_isolation(env):
    env.skipOnCluster()
    env.expect('JSON.SCHEMA.CREATE', 'local', 'true').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.DEL', 'local').error().contains('Schema not found')
        env.expect('JSON.SCHEMA.CREATE', 'local', 'false').ok()
        env.expect('JSON.SCHEMA.DEL', 'local').ok()
        env.expect('JSON.SCHEMA.GET', 'local').equal(None)
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.SCHEMA.GET', 'local').equal('true')
