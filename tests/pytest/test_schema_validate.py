import json
from common import *


def test_schema_validate_all_matching_schemas(env):
    key = 'user:vip:1'
    env.expect('JSON.SET', key, '$', '{"age":15,"name":42}').ok()
    env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
    schema = '{"properties":{"age":{"minimum":18},"name":{"type":"string"}}}'
    env.expect('JSON.SCHEMA.CREATE', 'profile', schema, 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SCHEMA.BIND', 'profile', 'PREFIX', 1, 'user:vip:', 'POLICY', 'ALWAYS').ok()
    env.expect('JSON.SCHEMA.CREATE', 'vip', '{"required":["id"]}', 'PREFIX', 1, 'user:vip:').ok()
    env.expect('JSON.SCHEMA.CREATE', 'other', 'false', 'PREFIX', 1, 'item:').ok()

    errors = env.cmd('JSON.SCHEMA.VALIDATE', key)
    env.assertEqual(sorted((name, path) for name, path, message in errors),
                    [('profile', "$['age']"), ('profile', "$['name']"), ('vip', '$')])
    env.assertTrue(all(message for _, _, message in errors))
    env.expect('JSON.GET', key).equal('{"age":15,"name":42}')
    env.expect('JSON.SET', key, '$', '{"age":18,"name":"Sam","id":1}').ok()
    env.expect('JSON.SCHEMA.VALIDATE', key).equal([])


def test_schema_validate_masks_document_values(env):
    env.expect('JSON.SET', 'doc:1', '$', '{"age":12}').ok()
    schema = '{"properties":{"age":{"minimum":18}}}'
    env.expect('JSON.SCHEMA.CREATE', 'adult', schema, 'PREFIX', 1, 'doc:').ok()
    env.expect('JSON.SCHEMA.VALIDATE', 'doc:1').equal([
        ['adult', "$['age']", 'value is less than the minimum of 18']
    ])
    env.expect('JSON.SET', 'doc:1', '$.age', '13').error().contains(
        "Schema 'adult' failed at $['age']: value is less than the minimum of 18")


def test_schema_validate_paths(env):
    schema = '{"properties":{"0":{"properties":{"a/b~":{"items":{"minimum":1}}}}}}'
    env.expect('JSON.SET', 'doc:1', '$', '{"0":{"a/b~":[1,0]}}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'nested', schema, 'PREFIX', 1, 'doc:', 'POLICY', 'ALWAYS').ok()
    errors = env.cmd('JSON.SCHEMA.VALIDATE', 'doc:1')
    paths = json.loads(env.cmd('JSON.PATH', 'doc:1', '$["0"]["a/b~"][1]'))
    env.assertEqual([row[1] for row in errors], paths)
    env.assertEqual([row[:2] for row in errors], [['nested', "$['0']['a/b~'][1]"]])


def test_schema_validate_errors(env):
    env.expect('JSON.SCHEMA.VALIDATE').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.VALIDATE', 'KEY', 'user:1').error().contains('wrong number of arguments')
    env.expect('JSON.SCHEMA.VALIDATE', 'missing').error().contains("doesn't exist")
    env.expect('SET', 'plain', 'text').true()
    env.expect('JSON.SCHEMA.VALIDATE', 'plain').error().contains('wrong Redis type')


def test_schema_validate_database_isolation(env):
    env.skipOnCluster()
    env.expect('JSON.SET', 'user:1', '$', 'null').ok()
    env.expect('JSON.SCHEMA.CREATE', 'local', 'false', 'PREFIX', 1, 'user:').ok()
    env.assertEqual(len(env.cmd('JSON.SCHEMA.VALIDATE', 'user:1')), 1)
    try:
        env.expect('SELECT', 1).true()
        env.expect('JSON.SET', 'user:1', '$', 'null').ok()
        env.expect('JSON.SCHEMA.VALIDATE', 'user:1').equal([])
    finally:
        env.expect('SELECT', 0).true()


def test_schema_validate_masks_root_document(env):
    env.expect('JSON.SET', 'doc:1', '$', '{"private":"sensitive data"}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'items', '{"type":"array"}', 'PREFIX', 1, 'doc:').ok()
    env.expect('JSON.SCHEMA.VALIDATE', 'doc:1').equal([
        ['items', '$', 'value is not of type "array"']
    ])


def test_schema_validate_limits_message_only(env):
    field = 'field' * 110
    schema = {'properties': {field: {'enum': ['😀' * 300]}}}
    env.expect('JSON.SET', 'doc:1', '$', json.dumps({field: 'secret'})).ok()
    env.expect('JSON.SCHEMA.CREATE', 'rule', json.dumps(schema), 'PREFIX', 1, 'doc:').ok()
    [(name, path, message)] = env.cmd('JSON.SCHEMA.VALIDATE', 'doc:1')
    env.assertEqual([name, path], ['rule', f"$['{field}']"])
    env.assertTrue(message.startswith('value is not one of "😀'))
    env.assertTrue(message.endswith('...'))
    env.assertTrue(len(message.encode('utf-8')) <= 512)


def test_validate_reports_remaining_errors_after_each_repair(env):
    key = 'doc:1'
    env.expect('JSON.SET', key, '$', '{"scores":[-1,2,-3],"name":""}').ok()
    env.expect('EXPIRE', key, 600).true()
    deadline = env.cmd('PEXPIRETIME', key)
    schema = '{"properties":{"scores":{"items":{"minimum":0}},"name":{"minLength":1}}}'
    env.expect('JSON.SCHEMA.CREATE', 'rules', schema, 'PREFIX', 1, 'doc:').ok()
    errors = env.cmd('JSON.SCHEMA.VALIDATE', key)
    env.assertEqual(sorted(e[1] for e in errors), ["$['name']", "$['scores'][0]", "$['scores'][2]"])
    env.expect('JSON.ARRPOP', key, '$.scores', 0).equal(['-1'])
    env.expect('JSON.STRAPPEND', key, '$.name', '"A"').equal([1])
    errors = env.cmd('JSON.SCHEMA.VALIDATE', key)
    env.assertEqual([e[1] for e in errors], ["$['scores'][1]"])
    env.expect('JSON.NUMINCRBY', key, '$.scores[1]', 3).equal('[0]')
    env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
    env.expect('PEXPIRETIME', key).equal(deadline)


def test_validate_recursive_reference_after_merge_and_delete(env):
    key = 'tree:1'
    env.expect('JSON.SET', key, '$', '{"id":1,"children":[{"id":2,"children":[{}]}]}').ok()
    schema = '{"required":["id"],"properties":{"children":{"items":{"$ref":"#"}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'tree', schema, 'PREFIX', 1, 'tree:').ok()
    errors = env.cmd('JSON.SCHEMA.VALIDATE', key)
    env.assertEqual([e[1] for e in errors], ["$['children'][0]['children'][0]"])
    env.expect('JSON.MERGE', key, '$.children[0].children[0]', '{"id":3}').ok()
    env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
    env.expect('JSON.DEL', key, '$..id').error().contains("Schema 'tree'")
    env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
    env.expect('JSON.GET', key, '$..id').equal('[1,2,3]')


def test_validate_repeated_prefixes_do_not_multiply_violations(env):
    key = 'a:b:c:1'
    env.expect('JSON.SET', key, '$', '-1').ok()
    for name in ('one', 'two'):
        env.expect('JSON.SCHEMA.CREATE', name, '{"minimum":0}', 'PREFIX', 3, 'a:', 'a:b:', 'a:b:c:').ok()
        env.expect('JSON.SCHEMA.BIND', name, 'PREFIX', 1, 'a:b:', 'POLICY', 'ALWAYS').ok()
    errors = env.cmd('JSON.SCHEMA.VALIDATE', key)
    env.assertEqual(sorted(e[:2] for e in errors), [['one', '$'], ['two', '$']])
    env.expect('JSON.SCHEMA.DEL', 'one').ok()
    env.expect('JSON.SCHEMA.UNBIND', 'two', 'PREFIX', 2, 'a:b:', 'a:b:c:').equal(2)
    env.assertEqual([e[:2] for e in env.cmd('JSON.SCHEMA.VALIDATE', key)], [['two', '$']])
