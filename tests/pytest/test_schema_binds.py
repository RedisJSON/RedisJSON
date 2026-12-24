from common import *


def test_schema_binds(env):
    env.expect('JSON.SCHEMA.CREATE', 'profile', 'true', 'PREFIX', 2, 'user:', 'admin:').ok()
    env.expect('JSON.SCHEMA.BIND', 'profile', 'PREFIX', 1, 'user:', 'POLICY', 'ALWAYS').ok()
    env.assertEqual(sorted(env.cmd('JSON.SCHEMA.BINDS', 'profile')),
                    [['admin:', 'MODIFIED_ONLY'], ['user:', 'ALWAYS']])
    env.expect('JSON.SCHEMA.BIND', 'profile', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.UNBIND', 'profile', 'PREFIX', 1, 'admin:').equal(1)
    env.expect('JSON.SCHEMA.BINDS', 'profile').equal([['user:', 'MODIFIED_ONLY']])
    env.expect('JSON.SCHEMA.UNBIND', 'profile', 'PREFIX', 1, 'user:').equal(1)
    env.expect('JSON.SCHEMA.BINDS', 'profile').equal([])


def test_schema_binds_binary_prefix(env):
    prefix = b'\x00\xff'
    env.expect('JSON.SCHEMA.CREATE', 'binary', 'true', 'PREFIX', 1, prefix, 'POLICY', 'ALWAYS').ok()
    result = env.getConnection().execute_command('JSON.SCHEMA.BINDS', 'binary', NEVER_DECODE=True)
    env.assertEqual(result, [[prefix, b'ALWAYS']])


def test_schema_binds_errors(env):
    env.expect('JSON.SCHEMA.BINDS').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.BINDS', 'profile', 'extra').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.BINDS', 'missing').error().contains('Schema not found')


def test_schema_binds_database_isolation(env):
    env.skipOnCluster()
    env.expect('JSON.SCHEMA.CREATE', 'local', 'true', 'PREFIX', 1, 'user:').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.CREATE', 'local', 'true').ok()
        env.expect('JSON.SCHEMA.BINDS', 'local').equal([])
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.SCHEMA.BINDS', 'local').equal([['user:', 'MODIFIED_ONLY']])
