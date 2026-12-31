"""Registry operations must update command enforcement and explicit validation together."""
from common import *


def test_duplicate_create_preserves_definition_bindings_and_enforcement(env):
    env.expect('JSON.SCHEMA.CREATE', 'age', '{"minimum":18}', 'PREFIX', 1, 'adult:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'age', 'false', 'PREFIX', 1, 'other:').error().contains('already exists')
    env.expect('JSON.SCHEMA.GET', 'age').equal('{"minimum":18}')
    env.expect('JSON.SCHEMA.BINDS', 'age').equal([['adult:', 'MODIFIED_ONLY']])
    env.expect('JSON.SET', 'adult:1', '$', '17').error().contains("Schema 'age'")
    env.expect('JSON.SET', 'adult:1', '$', '18').ok()
    env.expect('JSON.SET', 'other:1', '$', '17').ok()


def test_failed_compilation_leaves_no_prefix_or_reserved_name(env):
    for schema in ('{"$ref":"#/$defs/missing"}', '{"$ref":"#"}',
                   '{"properties":{"v":{"unsupported":true}}}', '{"minItems":-1}'):
        env.expect('JSON.SCHEMA.CREATE', 'bad', schema, 'PREFIX', 2, 'a:', 'b:').error()
        env.expect('JSON.SCHEMA.LIST').equal([])
        env.expect('JSON.SCHEMA.GET', 'bad').equal(None)
    env.expect('JSON.SCHEMA.CREATE', 'bad', 'false', 'PREFIX', 1, 'b:').ok()
    env.expect('JSON.SET', 'a:1', '$', '1').ok()
    env.expect('JSON.SET', 'b:1', '$', '1').error().contains("Schema 'bad'")


def test_invalid_rebind_does_not_partially_change_policy(env):
    env.expect('JSON.SET', 'a:1', '$', '{"n":-1}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'positive', '{"properties":{"n":{"minimum":0}}}',
               'PREFIX', 1, 'a:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.BIND', 'positive', 'PREFIX', 2, 'a:', 'b:', 'POLICY', 'bad').error()
    env.expect('JSON.SCHEMA.BINDS', 'positive').equal([['a:', 'ALWAYS']])
    env.expect('JSON.SET', 'a:1', '$.x', '1').error().contains("Schema 'positive'")
    env.expect('JSON.SET', 'b:1', '$', '{"n":-1}').ok()


def test_unbind_more_specific_prefix_restores_parent_policy(env):
    key = 'user:vip:1'
    env.expect('JSON.SET', key, '$', '{"n":-1}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'positive', '{"properties":{"n":{"minimum":0}}}',
               'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'positive', 'PREFIX', 1, 'user:vip:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SET', key, '$.x', '1').error().contains("Schema 'positive'")
    env.assertEqual(len(env.cmd('JSON.SCHEMA.VALIDATE', key)), 1)
    env.expect('JSON.SCHEMA.UNBIND', 'positive', 'PREFIX', 1, 'user:vip:').equal(1)
    env.expect('JSON.SET', key, '$.x', '1').ok()
    env.expect('JSON.SET', key, '$.n', '-2').error().contains("Schema 'positive'")
    env.expect('JSON.SCHEMA.UNBIND', 'positive', 'PREFIX', 1, 'user:').equal(1)
    env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
    env.expect('JSON.SET', key, '$.n', '-2').ok()


def test_delete_recreate_name_does_not_restore_old_prefixes(env):
    env.expect('JSON.SCHEMA.CREATE', 'n', '{"minimum":5}', 'PREFIX', 2, 'a:', 'b:').ok()
    env.expect('JSON.SET', 'a:1', '$', '5').ok()
    env.expect('JSON.SCHEMA.DEL', 'n').ok()
    env.expect('JSON.SCHEMA.CREATE', 'n', '{"maximum":2}', 'PREFIX', 1, 'b:').ok()
    env.expect('JSON.SCHEMA.BINDS', 'n').equal([['b:', 'MODIFIED_ONLY']])
    env.expect('JSON.SCHEMA.VALIDATE', 'a:1').equal([])
    env.expect('JSON.SET', 'a:1', '$', '3').ok()
    env.expect('JSON.SET', 'b:1', '$', '3').error().contains("Schema 'n'")
    env.expect('JSON.SET', 'b:1', '$', '2').ok()


def test_empty_prefix_and_exact_key_name_both_match(env):
    env.expect('JSON.SCHEMA.CREATE', 'lower', '{"minimum":1}', 'PREFIX', 1, '').ok()
    env.expect('JSON.SCHEMA.CREATE', 'upper', '{"maximum":5}', 'PREFIX', 1, 'abc').ok()
    for key in ('abc', 'abc:child'):
        env.expect('JSON.SET', key, '$', '0').error().contains("Schema 'lower'")
        env.expect('JSON.SET', key, '$', '6').error().contains("Schema 'upper'")
    env.expect('JSON.SET', 'ab', '$', '6').ok()
    env.expect('JSON.SCHEMA.UNBIND', 'lower', 'PREFIX', 1, '').equal(1)
    env.expect('JSON.SET', 'abc', '$', '0').ok()
    env.expect('JSON.SET', 'abc', '$', '6').error().contains("Schema 'upper'")


def test_unbind_binary_prefix_preserves_neighbor(env):
    left, right = b'k:\x00\xff', b'k:\x00\xfe'
    env.expect('JSON.SCHEMA.CREATE', 'deny', 'false', 'PREFIX', 2, left, right).ok()
    env.expect('JSON.SCHEMA.UNBIND', 'deny', 'PREFIX', 1, left).equal(1)
    env.expect('JSON.SET', left + b'1', '$', '1').ok()
    env.expect('JSON.SET', right + b'1', '$', '1').error().contains("Schema 'deny'")


def test_schema_survives_document_delete_and_type_change(env):
    env.expect('JSON.SCHEMA.CREATE', 'n', '{"minimum":1}', 'PREFIX', 1, 'doc:').ok()
    env.expect('JSON.SET', 'doc:1', '$', '2').ok()
    env.expect('JSON.DEL', 'doc:1').equal(1)
    env.expect('JSON.SET', 'doc:1', '$', '0').error().contains("Schema 'n'")
    env.expect('SET', 'doc:1', 'plain').true()
    env.expect('JSON.SCHEMA.VALIDATE', 'doc:1').error().contains('wrong Redis type')
    env.expect('DEL', 'doc:1').equal(1)
    env.expect('JSON.SET', 'doc:1', '$', '0').error().contains("Schema 'n'")
    env.expect('EXISTS', 'doc:1').equal(0)


def test_same_schema_name_and_key_are_independent_across_databases(env):
    env.skipOnCluster()
    env.expect('JSON.SCHEMA.CREATE', 'limit', '{"maximum":5}', 'PREFIX', 1, 'k:').ok()
    env.expect('JSON.SET', 'k:1', '$', '5').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.CREATE', 'limit', '{"minimum":6}', 'PREFIX', 1, 'k:').ok()
        env.expect('JSON.SET', 'k:1', '$', '5').error().contains("Schema 'limit'")
        env.expect('JSON.SET', 'k:1', '$', '6').ok()
        env.expect('JSON.SCHEMA.DEL', 'limit').ok()
        env.expect('JSON.SET', 'k:1', '$', '4').ok()
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.NUMINCRBY', 'k:1', '$', 1).error().contains("Schema 'limit'")
    env.expect('JSON.GET', 'k:1').equal('5')


def test_schema_flush_database_scope(env):
    if env.isCluster():
        env.skip()
    for mode in ('SYNC', 'ASYNC'):
        env.expect('JSON.SCHEMA.CREATE', 'blocked', 'false', 'PREFIX', 1, 'a:').ok()
        try:
            env.expect('SELECT', 1).true()
            env.expect('JSON.SCHEMA.CREATE', 'blocked', 'false', 'PREFIX', 1, 'a:').ok()
            # A database can have schemas even when it has no keys.
            env.expect('FLUSHDB', mode).true()
            env.expect('JSON.SCHEMA.LIST').equal([])
            env.expect('JSON.SET', 'a:1', '$', '1').ok()
            env.expect('JSON.SCHEMA.CREATE', 'local', 'true').ok()
        finally:
            env.expect('SELECT', 0).true()
        env.expect('JSON.SET', 'a:1', '$', '1').error().contains("Schema 'blocked'")
        env.expect('FLUSHALL', mode).true()
        env.expect('JSON.SCHEMA.LIST').equal([])
        try:
            env.expect('SELECT', 1).true()
            env.expect('JSON.SCHEMA.LIST').equal([])
        finally:
            env.expect('SELECT', 0).true()


def test_swapdb_moves_schemas_and_enforcement_with_keys(env):
    if env.isCluster():
        env.skip()
    env.expect('JSON.SCHEMA.CREATE', 'min', '{"minimum":5}', 'PREFIX', 1, 'a:').ok()
    env.expect('JSON.SET', 'a:1', '$', '8').ok()
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SCHEMA.CREATE', 'max', '{"maximum":5}', 'PREFIX', 1, 'a:').ok()
        env.expect('JSON.SET', 'a:1', '$', '2').ok()
        env.expect('SWAPDB', 0, 1).true()
        env.expect('JSON.GET', 'a:1').equal('8')
        env.expect('JSON.SCHEMA.LIST').equal(['min'])
        env.expect('JSON.SET', 'a:1', '$', '2').error().contains("Schema 'min'")
    finally:
        env.expect('SELECT', 0).true()
    env.expect('JSON.GET', 'a:1').equal('2')
    env.expect('JSON.SCHEMA.LIST').equal(['max'])
    env.expect('JSON.SET', 'a:1', '$', '8').error().contains("Schema 'max'")


def test_swapdb_with_only_one_registry(env):
    if env.isCluster():
        env.skip()
    env.expect('JSON.SCHEMA.CREATE', 'blocked', 'false', 'PREFIX', 1, 'a:').ok()
    env.expect('SWAPDB', 0, 1).true()
    env.expect('JSON.SCHEMA.LIST').equal([])
    env.expect('JSON.SET', 'a:1', '$', '1').ok()
    env.expect('SWAPDB', 0, 1).true()
    env.expect('SWAPDB', 0, 0).true()
    env.expect('JSON.SET', 'a:1', '$', '1').error().contains("Schema 'blocked'")
