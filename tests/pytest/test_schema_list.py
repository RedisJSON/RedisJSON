from common import *


def test_schema_list(env):
    env.expect('JSON.SCHEMA.LIST').equal([])
    env.expect('JSON.SCHEMA.CREATE', 'profile', 'true', 'PREFIX', 2, 'user:', 'admin:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'café', 'false').ok()
    env.assertEqual(sorted(env.cmd('JSON.SCHEMA.LIST')), ['café', 'profile'])
    env.expect('JSON.SCHEMA.DEL', 'profile').ok()
    env.expect('JSON.SCHEMA.LIST').equal(['café'])
    env.expect('JSON.SCHEMA.LIST', 'extra').error().contains('wrong number of arguments')


def test_schema_list_database_isolation(env):
    if env.isCluster():
        env.skip()
    env.expect('JSON.SCHEMA.CREATE', 'first', 'true').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.LIST').equal([])
        env.expect('JSON.SCHEMA.CREATE', 'second', 'true').ok()
        env.expect('JSON.SCHEMA.LIST').equal(['second'])
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.SCHEMA.LIST').equal(['first'])
