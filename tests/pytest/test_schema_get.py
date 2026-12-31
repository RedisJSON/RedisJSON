from common import *


def test_schema_get_original_definition(env):
    definition = ' {\n  "type": "object", "title": "café"\n} '
    env.expect('JSON.SCHEMA.CREATE', 'profile', definition, 'PREFIX', 2,
               'user:', 'admin:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.GET', 'profile').equal(definition)
    env.expect('JSON.SCHEMA.GET', 'missing').equal(None)


def test_schema_get_arity(env):
    env.expect('JSON.SCHEMA.GET').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.GET', 'profile', 'extra').error().contains('wrong number of arguments')


def test_schema_get_database_isolation(env):
    if env.isCluster():
        env.skip()
    env.expect('JSON.SCHEMA.CREATE', 'local', 'true').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.GET', 'local').equal(None)
        env.expect('JSON.SCHEMA.CREATE', 'local', 'false').ok()
        env.expect('JSON.SCHEMA.GET', 'local').equal('false')
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.SCHEMA.GET', 'local').equal('true')
