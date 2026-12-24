from common import *


def test_schema_create(env):
    env.expect('JSON.SCHEMA.CREATE', 'account', '{"type":"object"}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'account', '{"type":"object"}').error().contains('already exists')
    env.expect('JSON.SCHEMA.CREATE', 'account', 'false').error().contains('already exists')
    env.expect('JSON.SCHEMA.CREATE', 'default', 'true', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'age', '{"minimum":1}', 'PREFIX', 2,
               'user:', 'admin:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.CREATE', 'binary', 'true', 'prefix', 2,
               b'\x00\xff', 'POLICY', 'policy', 'modified_only').ok()


def test_schema_create_errors_are_atomic(env):
    env.expect('JSON.SCHEMA.CREATE', 'retry').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.CREATE', 'retry', '{').error().contains('Invalid schema JSON')
    env.expect('JSON.SCHEMA.CREATE', 'retry', '{"unsupported":1}').error().contains('#/unsupported')
    for options in [
        ('PREFIX',), ('PREFIX', 0), ('PREFIX', -1), ('PREFIX', 'abc'),
        ('PREFIX', 2, 'user:'), ('PREFIX', 9223372036854775807, 'user:'),
        ('PREFIX', 1, 'a', 'b'), ('PREFIX', 1, 'a', 'POLICY'),
        ('PREFIX', 1, 'a', 'POLICY', 'DISABLED'), ('POLICY', 'ALWAYS'),
        ('REPLACE',),
    ]:
        env.expect('JSON.SCHEMA.CREATE', 'retry', 'true', *options).error()
    env.expect('JSON.SCHEMA.CREATE', 'retry', 'true').ok()


def test_schema_create_database_isolation(env):
    if env.isCluster():
        env.skip()
    env.expect('JSON.SCHEMA.CREATE', 'isolated', 'true').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.CREATE', 'isolated', 'false').ok()
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.SCHEMA.CREATE', 'isolated', 'true').error().contains('already exists')
