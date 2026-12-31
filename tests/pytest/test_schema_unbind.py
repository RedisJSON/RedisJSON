from common import *


def test_schema_unbind_counts_only_removed_bindings(env):
    env.expect('JSON.SET', 'user:1', '$', '{"age":21}').ok()
    env.expect('EXPIRE', 'user:1', 600).true()
    env.expect('JSON.SCHEMA.CREATE', 'profile', 'true', 'PREFIX', 3, 'user:', 'user:vip:', 'admin:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'other', 'true', 'PREFIX', 1, 'user:').ok()

    args = ('JSON.SCHEMA.UNBIND', 'profile', 'PREFIX', 4, 'user:', 'missing:', 'admin:', 'user:')
    env.expect(*args).equal(2)
    env.expect(*args).equal(0)
    env.expect('JSON.SCHEMA.UNBIND', 'other', 'PREFIX', 1, 'user:').equal(1)
    env.expect('JSON.SCHEMA.UNBIND', 'profile', 'PREFIX', 1, 'user:vip:').equal(1)
    env.expect('JSON.SCHEMA.GET', 'profile').equal('true')
    env.expect('JSON.GET', 'user:1').equal('{"age":21}')
    env.assertGreater(env.cmd('TTL', 'user:1'), 0)


def test_schema_unbind_errors_preserve_bindings(env):
    env.expect('JSON.SCHEMA.UNBIND', 'missing', 'PREFIX', 1, 'x').error().contains('Schema not found')
    env.expect('JSON.SCHEMA.CREATE', 'keep', 'true', 'PREFIX', 1, 'x').ok()
    env.expect('JSON.SCHEMA.UNBIND', 'keep').error().contains('wrong number of arguments')
    for options in [
        ('KEY', 1, 'x'), ('PREFIX', 0, 'x'), ('PREFIX', -1, 'x'), ('PREFIX', 'bad', 'x'),
        ('PREFIX', 2, 'x'), ('PREFIX', 1, 'x', 'y'), ('PREFIX', 1, 'x', 'POLICY', 'ALWAYS'),
    ]:
        env.expect('JSON.SCHEMA.UNBIND', 'keep', *options).error()
    env.expect('JSON.SCHEMA.UNBIND', 'keep', 'PREFIX', 1, 'x').equal(1)


def test_schema_unbind_literal_prefixes(env):
    env.expect('JSON.SCHEMA.CREATE', 'binary', 'true').ok()
    env.expect('JSON.SCHEMA.BIND', 'binary', 'PREFIX', 3, b'\x00\xff', '', 'POLICY').ok()
    env.expect('JSON.SCHEMA.UNBIND', 'binary', 'prefix', 3, 'POLICY', '', b'\x00\xff').equal(3)


def test_schema_unbind_database_isolation(env):
    env.skipOnCluster()
    env.expect('JSON.SCHEMA.CREATE', 'local', 'true', 'PREFIX', 1, 'x').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.CREATE', 'local', 'true').ok()
        env.expect('JSON.SCHEMA.UNBIND', 'local', 'PREFIX', 1, 'x').equal(0)
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.SCHEMA.UNBIND', 'local', 'PREFIX', 1, 'x').equal(1)
