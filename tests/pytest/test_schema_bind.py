from common import *


def test_schema_bind(env):
    env.expect('JSON.SCHEMA.CREATE', 'profile', '{"type":"object"}').ok()
    env.expect('JSON.SCHEMA.BIND', 'profile', 'PREFIX', 2, 'user:', 'user:vip:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.BIND', 'profile', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'profile', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'profile', 'prefix', 2, b'\x00\xff', 'POLICY', 'policy', 'modified_only').ok()
    env.expect('JSON.SCHEMA.CREATE', 'other', 'true').ok()
    env.expect('JSON.SCHEMA.BIND', 'other', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.GET', 'profile').equal('{"type":"object"}')


def test_schema_bind_errors(env):
    env.expect('JSON.SCHEMA.BIND', 'missing', 'PREFIX', 1, 'user:').error().contains('Schema not found')
    env.expect('JSON.SCHEMA.CREATE', 'account', 'true').ok()
    env.expect('JSON.SCHEMA.BIND', 'account').error().contains('wrong number of arguments')
    for options in [
        ('KEY', 1, 'user:'), ('PREFIX', 0, 'user:'), ('PREFIX', -1, 'user:'),
        ('PREFIX', 2, 'user:'), ('PREFIX', 1, 'user:', 'extra'),
        ('PREFIX', 1, 'user:', 'POLICY'), ('PREFIX', 1, 'user:', 'POLICY', 'DISABLED'),
        ('PREFIX', 1, 'user:', 'POLICY', 'ALWAYS', 'extra'),
    ]:
        env.expect('JSON.SCHEMA.BIND', 'account', *options).error()


def test_schema_bind_database_isolation(env):
    env.skipOnCluster()
    env.expect('JSON.SCHEMA.CREATE', 'local', 'true').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.BIND', 'local', 'PREFIX', 1, 'user:').error().contains('Schema not found')
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.SCHEMA.BIND', 'local', 'PREFIX', 1, 'user:').ok()
