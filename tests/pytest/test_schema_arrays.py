import json
from common import *


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def test_arrappend_root(env):
    for key in _both_policies(env, '{"maxItems":4,"items":{"minimum":0}}'):
        env.expect('JSON.SET', key, '$', '[]').ok()
        env.expect('JSON.ARRAPPEND', key, '.', '1').equal(1)
        env.expect('JSON.ARRAPPEND', key, '$', '2', '3').equal([3])
        env.expect('JSON.ARRAPPEND', key, '$', '-1').error().contains('$[3]')
        env.expect('JSON.ARRAPPEND', key, '.', '4', '5').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('[1,2,3]')


def test_arrappend_duplicate_targets_and_reply_order(env):
    for key in _both_policies(env, '{"items":{"maxItems":3}}'):
        doc = '[[1],null,[2,3]]'
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.ARRAPPEND', key, '$[2,0,2]', '4').error().contains('$[2]')
        env.expect('JSON.GET', key).equal(doc)
        env.expect('JSON.ARRAPPEND', key, '$[0,2,1,0]', '4').equal([2, 3, None, 3])
        env.expect('JSON.GET', key).equal('[[1,4,4],null,[2,3,4]]')


def test_arrappend_conditional_final_state(env):
    schema = '{"if":{"properties":{"a":{"minItems":1}}},"then":{"properties":{"b":{"minItems":1}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":[],"b":[]}').ok()
        env.expect('JSON.ARRAPPEND', key, '.a', '1').error().contains("Schema 'rule'")
        env.expect('JSON.ARRAPPEND', key, '$.*', '1').equal([1, 1])
        env.expect('JSON.GET', key).equal('{"a":[1],"b":[1]}')


def test_arrappend_nested_targets(env):
    schema = '{"properties":{"a":{"items":{"maxItems":2}}}}'
    for key in _both_policies(env, schema):
        doc = '{"a":[[1],[2,3]]}'
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('EXPIRE', key, 600).true()
        expiry = env.cmd('PEXPIRETIME', key)
        env.expect('JSON.ARRAPPEND', key, '$..*', '4').error().contains("$['a'][1]")
        env.expect('JSON.GET', key).equal(doc)
        env.expect('PEXPIRETIME', key).equal(expiry)


def test_arrappend_deep_creation_and_existing_targets():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"additionalProperties":{"properties":{"stats":{"properties":{"a":{"maxItems":2}}}}}}'
    for key in _both_policies(env, schema):
        doc = '{"x":{"stats":{"a":[1]}},"y":{}}'
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.ARRAPPEND', key, '$["y","x","y","y"].stats.a', '2').error().contains("$['y']")
        env.expect('JSON.GET', key).equal(doc)
        env.expect('JSON.ARRAPPEND', key, '$["y","x","y"].stats.a', '2').equal([1, 2, 2])
        env.expect('JSON.GET', key).equal('{"x":{"stats":{"a":[1,2]}},"y":{"stats":{"a":[2,2]}}}')


def test_arrappend_existing_violation_and_noops(env):
    doc = '{"age":-1,"a":[]}'
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', doc).ok()
    _both_policies(env, '{"properties":{"age":{"minimum":0}}}')
    env.expect('JSON.ARRAPPEND', 'strict:1', '$.age', '1').equal([None])
    env.expect('JSON.ARRAPPEND', 'strict:1', '$.missing', '1').equal([])
    env.expect('JSON.ARRAPPEND', 'strict:1', '$.a', '1').error().contains("$['age']")
    env.expect('JSON.GET', 'strict:1').equal(doc)
    env.expect('JSON.ARRAPPEND', 'partial:1', '$.a', '1').equal([1])
    env.expect('JSON.GET', 'partial:1', '.a').equal('[1]')


def test_arrappend_packed_array(env):
    for key in _both_policies(env, '{"items":{"type":"number","maximum":500}}'):
        env.expect('JSON.SET', key, '$', '[1,2]').ok()
        env.expect('JSON.ARRAPPEND', key, '$', '300').equal([3])
        env.expect('JSON.ARRAPPEND', key, '$', '1.5', '501').error().contains('$[4]')
        env.expect('JSON.GET', key).equal('[1,2,300]')
        env.expect('JSON.ARRAPPEND', key, '$', '1.5').equal([4])
        env.expect('JSON.GET', key).equal('[1,2,300,1.5]')


def test_arrinsert_index_and_item_validation(env):
    for key in _both_policies(env, '{"items":{"minimum":0},"maxItems":5}'):
        env.expect('JSON.SET', key, '$', '[1,4]').ok()
        env.expect('JSON.ARRINSERT', key, '.', -1, '2', '3').equal(4)
        env.expect('JSON.ARRINSERT', key, '$', 1, '-1').error().contains('$[1]')
        env.expect('JSON.ARRINSERT', key, '$', 4, '5', '6').error().contains("Schema 'rule'")
        env.expect('JSON.ARRINSERT', key, '$', -5, '0').error().contains('index out of bounds')
        env.expect('JSON.GET', key).equal('[1,2,3,4]')


def test_arrinsert_repeated_negative_index(env):
    schema = '{"items":{"enum":[[1,4],[1,2,3,2,3,4]]}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '[[1,4]]').ok()
        env.expect('JSON.ARRINSERT', key, '$[0]', -1, '2', '3').error().contains('$[0]')
        env.expect('JSON.ARRINSERT', key, '$[0,0]', -1, '2', '3').equal([4, 6])
        env.expect('JSON.GET', key).equal('[[1,2,3,2,3,4]]')


def test_arrinsert_deep_creation_and_existing_targets():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"additionalProperties":{"properties":{"data":{"properties":{"a":{"maxItems":2}}}}}}'
    doc = '{"x":{"data":{"a":[1]}},"y":{}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.ARRINSERT', key, '$.y.data.a', 1, '0').equal([])
        env.expect('JSON.ARRINSERT', key, '$["x","y","x"].data.a', 0, '2').error().contains("$['x']")
        env.expect('JSON.GET', key).equal(doc)
        env.expect('JSON.ARRINSERT', key, '$["y","x","y"].data.a', 0, '2').equal([1, 2, 2])
        env.expect('JSON.GET', key).equal('{"x":{"data":{"a":[2,1]}},"y":{"data":{"a":[2,2]}}}')


def test_arrpop_repeated_indices_and_clamping(env):
    schema = '{"items":{"enum":[[1,2,3,4],[1,4],[1,2],[3,4]]}}'
    for key in _both_policies(env, schema):
        for index, popped, final in [(1, ['2', '3'], '[1,4]'), (-2, ['3', '2'], '[1,4]'),
                                     (99, ['4', '3'], '[1,2]'), (-99, ['1', '2'], '[3,4]')]:
            env.expect('JSON.SET', key, '$', '[[1,2,3,4]]').ok()
            env.expect('JSON.ARRPOP', key, '$[0]', index).error().contains('$[0]')
            env.expect('JSON.ARRPOP', key, '$[0,0]', index).equal(popped)
            env.expect('JSON.GET', key, '.[0]').equal(final)


def test_arrpop_empty_and_null(env):
    for key in _both_policies(env, '{"type":"array"}'):
        env.expect('JSON.SET', key, '$', '[[null],[],1]').ok()
        env.expect('JSON.ARRPOP', key, '$[0,1,2,0]').equal(['null', None, None, None])
        env.expect('JSON.ARRPOP', key, '.[1]').equal(None)
        env.expect('JSON.GET', key).equal('[[],[],1]')


def test_arrtrim_repeated_range(env):
    for key in _both_policies(env, '{"items":{"minItems":2}}'):
        doc = '[[1,2,3,4],[5,6]]'
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.ARRTRIM', key, '$[0,0]', 1, -2).error().contains('$[0]')
        env.expect('JSON.GET', key).equal(doc)
        env.expect('JSON.ARRTRIM', key, '$[0,0]', 1, -1).equal([3, 2])
        env.expect('JSON.ARRTRIM', key, '$[0]', 5, 10).error().contains('$[0]')
        env.expect('JSON.GET', key).equal('[[3,4],[5,6]]')


def test_array_commands_atomic_multi_target_failure(env):
    schema = '{"properties":{"b":{"minItems":2,"maxItems":2}}}'
    doc = '{"a":[1,2,3],"b":[4,5]}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('EXPIRE', key, 600).true()
        expiry = env.cmd('PEXPIRETIME', key)
        for cmd, args in [('ARRINSERT', (0, '0')), ('ARRPOP', (0,)), ('ARRTRIM', (1, -1))]:
            env.expect('JSON.' + cmd, key, '$.*', *args).error().contains("$['b']")
            env.expect('JSON.GET', key).equal(doc)
            env.expect('PEXPIRETIME', key).equal(expiry)


def test_array_commands_nested_matches(env):
    for key in _both_policies(env, '{"properties":{"a":{"items":{"minItems":1}}}}'):
        doc = '{"a":[[1],[2,3]]}'
        env.expect('JSON.SET', key, '$', doc).ok()
        # Removing the second child leaves the first empty. Reject the entire command.
        env.expect('JSON.ARRPOP', key, '$..*', -1).error().contains("$['a'][0]")
        env.expect('JSON.GET', key).equal(doc)
        # Removing the first child discards its empty result. The remaining child moves to 0.
        env.expect('JSON.ARRPOP', key, '$..*', 0).equal(['[]', '1', '2', None, None, None])
        env.expect('JSON.GET', key).equal('{"a":[[3]]}')
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.ARRTRIM', key, '$..*', 1, -1).equal([1, 0, 1, None, None, None])
        env.expect('JSON.GET', key).equal('{"a":[[3]]}')
        env.expect('JSON.ARRINSERT', key, '$..*', 0, '[4]').equal([2, 2, None])
        env.expect('JSON.GET', key).equal('{"a":[[4],[[4],3]]}')


def test_array_commands_legacy_reply_order(env):
    for key in _both_policies(env, '{"type":"object"}'):
        env.expect('JSON.SET', key, '$', '{"z":[3,4,5],"a":[1]}').ok()
        env.expect('JSON.ARRINSERT', key, '.*', 0, '0').equal(4)
        env.expect('JSON.ARRPOP', key, '.*').equal('5')
        env.expect('JSON.ARRTRIM', key, '.*', 1, -1).equal(2)


def test_arrpop_resp3():
    env = Env(protocol=3, decodeResponses=True)
    for key in _both_policies(env, '{"minItems":1}'):
        env.expect('JSON.SET', key, '$', '[0,{"a":1}]').ok()
        env.expect('JSON.ARRPOP', key, 'FORMAT', 'EXPAND', '$').equal([{'a': 1}])
        env.expect('JSON.ARRPOP', key).error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('[0]')


def test_arrinsert_legacy_creation_preserves_numeric_key_ties():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    for key in _both_policies(env, '{"type":"object"}'):
        env.expect('JSON.SET', key, '$', '{"1":{},"01":{"d":{"v":[1]}}}').ok()
        env.expect('JSON.ARRINSERT', key, '.*.d.v', 0, '7').equal(2)
        env.expect('JSON.GET', key).equal('{"1":{"d":{"v":[7]}},"01":{"d":{"v":[7,1]}}}')


def test_array_incremental_validation_with_invalid_retained_item(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '[-1,2,3]').ok()
    _both_policies(env, '{"type":"array","items":{"minimum":0},"minItems":2,"maxItems":5}')
    for command, args in [('ARRAPPEND', ('4',)), ('ARRINSERT', (1, '5')),
                          ('ARRPOP', (-1,)), ('ARRTRIM', (0, 1))]:
        env.expect('JSON.' + command, 'strict:1', '$', *args).error().contains('$[0]')
    env.expect('JSON.GET', 'strict:1').equal('[-1,2,3]')

    key = 'partial:1'
    env.expect('JSON.ARRAPPEND', key, '$', '4', '-2').error().contains('$[4]')
    env.expect('JSON.ARRINSERT', key, '$', 1, '-2').error().contains('$[1]')
    env.expect('JSON.ARRAPPEND', key, '$', '4').equal([4])
    env.expect('JSON.ARRINSERT', key, '$', 1, '5').equal([5])
    env.expect('JSON.ARRAPPEND', key, '$', '6').error()
    env.expect('JSON.ARRPOP', key, '$', -1).equal(['4'])
    env.expect('JSON.ARRTRIM', key, '$', 0, 1).equal([2])
    env.expect('JSON.ARRPOP', key, '$', -1).error()
    env.expect('JSON.GET', key).equal('[-1,5]')


def test_array_incremental_item_error_path(env):
    schema = '{"properties":{"a":{"items":{"properties":{"x":{"minimum":0}}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":[{}]}').ok()
        env.expect('JSON.ARRAPPEND', key, '$.a', '{}', '{"x":-1}').error().contains("$['a'][2]['x']")
        env.expect('JSON.GET', key).equal('{"a":[{}]}')


def test_array_condition_checks_retained_items(env):
    schema = '{"if":{"minItems":2},"then":{"items":{"minimum":0}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '[-1]').ok()
        env.expect('JSON.ARRAPPEND', key, '$', '2').error().contains('$[0]')
        env.expect('JSON.GET', key).equal('[-1]')


def test_array_incremental_type_declarations(env):
    for i, types in enumerate(['array', ['array'], ['null', 'array'], ['null', 'object']]):
        prefix = f'type{i}:'
        key = prefix + '1'
        env.expect('JSON.SET', key, '$', '[-1,2]').ok()
        schema = json.dumps({'type': types, 'items': {'minimum': 0}})
        env.expect('JSON.SCHEMA.CREATE', f'rule{i}', schema, 'PREFIX', 1, prefix).ok()
        if 'array' in types:
            env.expect('JSON.ARRAPPEND', key, '$', '3').equal([3])
            env.expect('JSON.ARRAPPEND', key, '$', '-2').error().contains('$[3]')
        else:
            env.expect('JSON.ARRAPPEND', key, '$', '3').error()
            env.expect('JSON.GET', key).equal('[-1,2]')


def test_array_repeated_insert_checks_final_length_and_new_items(env):
    schema = '{"items":{"items":{"minimum":0},"maxItems":5}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '[[1],[2,3]]').ok()
        env.expect('JSON.ARRINSERT', key, '$[0,1,1]', 0, '4', '5').error().contains('$[1]')
        env.expect('JSON.ARRINSERT', key, '$[0,0]', 0, '4', '-1').error().contains('$[0][1]')
        env.expect('JSON.GET', key).equal('[[1],[2,3]]')
        env.expect('JSON.ARRINSERT', key, '$[0,0]', 0, '4', '5').equal([3, 5])
        env.expect('JSON.GET', key).equal('[[4,5,4,5,1],[2,3]]')


def test_array_pop_repeated_target_cannot_cross_minimum(env):
    for key in _both_policies(env, '{"items":{"minItems":1}}'):
        env.expect('JSON.SET', key, '$', '[[1,2,3],[4,5]]').ok()
        env.expect('JSON.ARRPOP', key, '$[0,1,1]', -1).error().contains('$[1]')
        env.expect('JSON.GET', key).equal('[[1,2,3],[4,5]]')
        env.expect('JSON.ARRPOP', key, '$[0,0]', -1).equal(['3', '2'])
        env.expect('JSON.GET', key).equal('[[1],[4,5]]')


def test_array_incremental_repairs_preexisting_length_violation(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '{"short":[1],"long":[1,2,3,4,5]}').ok()
    _both_policies(env, '{"additionalProperties":{"minItems":3,"maxItems":3}}')
    env.expect('JSON.ARRAPPEND', 'partial:1', '$.short', '2').equal([2])
    env.expect('JSON.ARRPOP', 'partial:1', '$.long').equal(['5'])
    env.assertEqual(len(env.cmd('JSON.SCHEMA.VALIDATE', 'partial:1')), 2)
    env.expect('JSON.ARRINSERT', 'partial:1', '$.short', 0, '0').equal([3])
    env.expect('JSON.ARRTRIM', 'partial:1', '$.long', 1, -1).equal([3])
    env.expect('JSON.SCHEMA.VALIDATE', 'partial:1').equal([])
    env.expect('JSON.ARRAPPEND', 'strict:1', '$.short', '2').error().contains("Schema 'rule'")
    env.expect('JSON.ARRPOP', 'strict:1', '$.long').error().contains("Schema 'rule'")
    env.expect('JSON.GET', 'strict:1').equal('{"short":[1],"long":[1,2,3,4,5]}')


def test_array_items_false_and_empty_array(env):
    for key in _both_policies(env, '{"items":false}'):
        env.expect('JSON.SET', key, '$', '[]').ok()
        env.expect('JSON.ARRAPPEND', key, '$', 'null').error().contains('$[0]')
        env.expect('JSON.ARRINSERT', key, '$', 0, '{}').error().contains('$[0]')
        env.expect('JSON.GET', key).equal('[]')


def test_array_ref_and_sibling_constraints_on_new_items(env):
    schema = ('{"$defs":{"positive":{"minimum":1}},'
              '"items":{"$ref":"#/$defs/positive","maximum":3}}')
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '[2]').ok()
        env.expect('JSON.ARRAPPEND', key, '$', '3', '0').error().contains('$[2]')
        env.expect('JSON.ARRINSERT', key, '$', 0, '4').error().contains('$[0]')
        env.expect('JSON.ARRAPPEND', key, '$', '1', '3').equal([3])
        env.expect('JSON.GET', key).equal('[2,1,3]')


def test_array_enum_requires_the_complete_result(env):
    for key in _both_policies(env, '{"enum":[[1],[1,2]]}'):
        env.expect('JSON.SET', key, '$', '[1]').ok()
        env.expect('JSON.ARRINSERT', key, '$', 0, '2').error().contains("Schema 'rule'")
        env.expect('JSON.ARRAPPEND', key, '$', '2').equal([2])
        env.expect('JSON.ARRTRIM', key, '$', 1, -1).error().contains("Schema 'rule'")
        env.expect('JSON.ARRPOP', key, '$', 0).error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('[1,2]')


def test_array_unrelated_keywords_do_not_revalidate_retained_items(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '[-1,2]').ok()
    schema = {
        'type': ['array', 'object', 'string', 'number'],
        'items': {'minimum': 0},
        'properties': {'id': {'const': 1}}, 'required': ['id'], 'additionalProperties': False,
        'minProperties': 1, 'maxProperties': 2, 'minLength': 1, 'maxLength': 12,
        'minimum': 0, 'maximum': 10, 'exclusiveMinimum': 0, 'exclusiveMaximum': 10,
        'multipleOf': 2,
    }
    _both_policies(env, json.dumps(schema))
    env.expect('JSON.ARRAPPEND', 'strict:1', '$', '3').error().contains('$[0]')
    key = 'partial:1'
    env.expect('JSON.ARRAPPEND', key, '$', '3').equal([3])
    env.expect('JSON.ARRINSERT', key, '$', 1, '4').equal([4])
    env.expect('JSON.ARRPOP', key, '$', -1).equal(['3'])
    env.expect('JSON.ARRTRIM', key, '$', 0, 1).equal([2])
    env.expect('JSON.ARRAPPEND', key, '$', '-2').error().contains('$[2]')
    env.expect('JSON.GET', key).equal('[-1,4]')


def test_array_whole_value_rules_still_reject_appends(env):
    for i, schema in enumerate((
        'false',
        '{"const":[1]}',
        '{"if":true,"then":false}',
        '{"if":false,"else":false}',
        '{"$defs":{"fixed":{"const":[1]}},"$ref":"#/$defs/fixed","items":{"minimum":0}}',
    )):
        prefix = f'whole{i}:'
        key = prefix + '1'
        env.expect('JSON.SET', key, '$', '[1]').ok()
        env.expect('JSON.SCHEMA.CREATE', f'rule{i}', schema, 'PREFIX', 1, prefix).ok()
        env.expect('JSON.ARRAPPEND', key, '$', '2').error().contains(f"Schema 'rule{i}'")
        env.expect('JSON.GET', key).equal('[1]')
