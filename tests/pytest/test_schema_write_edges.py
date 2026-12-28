import json
from common import *


def _dumps(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':'))


def test_schema_number_edges(env):
    schema = {'properties': {'i': {'type': 'integer'}, 'z': {'minimum': 0},
                             'u': {'maximum': 18446744073709551615}, 'm': {'multipleOf': 0.01}}}
    env.expect('JSON.SCHEMA.CREATE', 'num', _dumps(schema), 'PREFIX', 1, 'n:', 'POLICY', 'ALWAYS').ok()

    # Draft 2020-12 treats any number with a zero fractional part as an integer.
    for value in ['1', '1.0', '1e2', '-0', '9223372036854775807', '18446744073709551615']:
        env.expect('JSON.SET', 'n:1', '$', f'{{"i":{value}}}').ok()
    env.expect('JSON.SET', 'n:1', '$', '{"i":1.5}').error().contains('1.5 is not of type "integer"')

    for value in ['0', '-0', '-0.0', '1e-300']:
        env.expect('JSON.SET', 'n:2', '$', f'{{"z":{value}}}').ok()
    env.expect('JSON.SET', 'n:2', '$', '{"z":-1e-300}').error().contains('less than the minimum of 0')

    env.expect('JSON.SET', 'n:3', '$', '{"u":18446744073709551615}').ok()
    env.expect('JSON.SET', 'n:3', '$', '{"u":18446744073709551616}').error().contains('greater than the maximum')
    env.expect('JSON.GET', 'n:3').equal('{"u":18446744073709551615}')

    # Decimal multiples must not fail on binary rounding (0.07 / 0.01 == 7.000000000000001).
    for value in ['0.07', '0.1', '0.3', '1.23', '-4.56']:
        env.expect('JSON.SET', 'n:4', '$', f'{{"m":{value}}}').ok()
    env.expect('JSON.SET', 'n:4', '$', '{"m":0.075}').error().contains('is not a multiple of 0.01')


def test_schema_typed_arrays(env):
    schema = '{"properties":{"v":{"items":{"type":"integer","maximum":3}}}}'
    env.expect('JSON.SCHEMA.CREATE', 'typed', schema, 'PREFIX', 1, 'f:').ok()
    env.expect('JSON.SET', 'f:1', '$', '{"v":[1,2,3]}', 'FPHA', 'FP32').ok()
    env.expect('JSON.SET', 'f:2', '$', '{"v":[1.5]}', 'FPHA', 'FP32').error().contains(
        "Schema 'typed' failed at $['v'][0]: 1.5 is not of type \"integer\"")
    env.expect('JSON.SET', 'f:2', '$', '{"v":[4]}', 'FPHA', 'BF16').error().contains(
        "failed at $['v'][0]: 4.0 is greater than the maximum of 3")
    env.expect('EXISTS', 'f:2').equal(0)
    env.expect('JSON.SET', 'f:1', '$.v[1]', '2.5').error().contains("failed at $['v'][1]")
    env.expect('JSON.SET', 'f:1', '$.v[-1]', '4').error().contains("failed at $['v'][2]")
    env.expect('JSON.SET', 'f:1', '$.v[0]', '0').ok()


def test_schema_string_length_counts_code_points(env):
    schema = '{"properties":{"s":{"maxLength":1},"t":{"minLength":2}}}'
    env.expect('JSON.SCHEMA.CREATE', 'len', schema, 'PREFIX', 1, 's:').ok()
    for text in ['é', '日', '\u00e9']:
        env.expect('JSON.SET', 's:1', '$', _dumps({'s': text})).ok()
        env.expect('JSON.SET', 's:1', '$', _dumps({'t': text * 2})).ok()
    env.expect('JSON.SET', 's:1', '$', '{"s":"ab"}').error().contains('"ab" is longer than 1 character')
    env.expect('JSON.SET', 's:1', '$', '{"t":"a"}').error().contains('"a" is shorter than 2 characters')


def test_schema_violation_paths_match_json_path(env):
    schema = {'properties': {"it's": {'type': 'string'}, 'a b': {'type': 'string'},
                             '0': {'items': {'type': 'string'}}}}
    env.expect('JSON.SCHEMA.CREATE', 'names', _dumps(schema), 'PREFIX', 1, 'q:').ok()
    env.expect('JSON.SET', 'q:1', '$', _dumps({"it's": 'x', 'a b': 'x', '0': ['x']})).ok()
    for query, value in [('$["it\'s"]', '1'), ('$["a b"]', '1'), ('$["0"][0]', '1')]:
        normalized = json.loads(env.cmd('JSON.PATH', 'q:1', query))
        env.assertEqual(len(normalized), 1)
        env.expect('JSON.SET', 'q:1', query, value).error().contains(f'failed at {normalized[0]}:')


def test_schema_empty_prefix_binds_every_key_in_its_database(env):
    env.expect('JSON.SCHEMA.CREATE', 'objects', '{"type":"object"}', 'PREFIX', 1, '').ok()
    for key in ['a', '', 'user:1', b'\xff']:
        env.expect('JSON.SET', key, '$', '1').error().contains("Schema 'objects' failed at $")
        env.expect('JSON.SET', key, '$', '{}').ok()
    if not env.isCluster():
        env.expect('SELECT', 1).true()
        env.expect('JSON.SET', 'a', '$', '1').ok()


def test_schema_always_validates_every_executed_write(env):
    # ALWAYS checks the whole document for every write that runs, even one that keeps the value.
    # Writes that do not run (NX on an existing path, no matching path) skip validation.
    env.expect('JSON.SET', 'w:1', '$', '{"a":1,"b":"bad","t":true}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'strict', '{"properties":{"b":{"type":"integer"}}}',
               'PREFIX', 1, 'w:', 'POLICY', 'ALWAYS').ok()
    for args in [('JSON.SET', 'w:1', '$.a', '1'), ('JSON.SET', 'w:1', '$.c', '1'), ('JSON.TOGGLE', 'w:1', '$.t'),
                 ('JSON.CLEAR', 'w:1', '$.a'), ('JSON.DEL', 'w:1', '$.a')]:
        env.expect(*args).error().contains("Schema 'strict' failed at $['b']")
    env.expect('JSON.SET', 'w:1', '$.a', '2', 'NX').equal(None)
    env.expect('JSON.TOGGLE', 'w:1', '$.a').equal([None])
    env.expect('JSON.CLEAR', 'w:1', '$.missing').equal(0)
    env.expect('JSON.DEL', 'w:1', '$.missing').equal(0)
    env.expect('JSON.GET', 'w:1').equal('{"a":1,"b":"bad","t":true}')
    # Removing the violation is allowed and makes the document valid.
    env.expect('JSON.DEL', 'w:1', '$.b').equal(1)
    env.expect('JSON.SET', 'w:1', '$.c', '1').ok()


def test_schema_copy_reads_from_a_bound_source(env):
    # Only the destination is validated: an invalid source document can still be copied out.
    env.expect('JSON.SET', 'src:{1}', '$', '{"x":"bad"}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'src', '{"properties":{"x":{"type":"integer"}}}', 'PREFIX', 1, 'src:',
               'POLICY', 'ALWAYS').ok()
    env.expect('JSON.COPY', 'src:{1}', '$', 'free:{1}', '$').noError()
    env.expect('JSON.GET', 'free:{1}').equal('{"x":"bad"}')
    env.expect('JSON.COPY', 'src:{1}', '$.x', 'src:{1}', '$.y').error().contains("Schema 'src' failed at $['x']")
    env.expect('JSON.GET', 'src:{1}').equal('{"x":"bad"}')


def test_schema_auto_created_ancestors_meet_every_rule():
    # Objects a deep JSON.SET creates are checked like any other value. The existing tests cover
    # `required` on the first new object; these are the other rules a new object can break:
    # additionalProperties (false and schema-valued), type, and rules on a middle level of the chain.
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = _dumps({'additionalProperties': False, 'properties': {
        'open': {},
        'nums': {'additionalProperties': {'type': 'number'}},
        'list': {'type': 'array'},
        'a': {'properties': {'b': {'additionalProperties': False, 'properties': {'c': {'type': 'string'}}}}}}})
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    original = '{"open":{},"nums":{},"a":{}}'
    # MODIFIED_ONLY checks a new root member against its own subschema (`false`); ALWAYS checks the root.
    extra_path = {'partial:1': "$['extra']", 'strict:1': '$'}
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$.list.k', '1').error().contains("Schema 'rule' failed at $['list']:")
        env.expect('EXISTS', key).equal(0)
        env.expect('JSON.SET', key, '$', original).ok()
        for path, error_path in [('$.extra.k', extra_path[key]), ('$.nums.n.k', "$['nums']['n']"), ('$.list.k', "$['list']"),
                                 ('$.a.b.c.d', "$['a']['b']['c']"), ('$.a.b.x.y', "$['a']['b']")]:
            env.expect('JSON.SET', key, path, '1').error().contains(f"Schema 'rule' failed at {error_path}:")
            env.expect('JSON.GET', key).equal(original)
        env.expect('JSON.SET', key, '$.open.p.q', '1').ok()
        env.expect('JSON.SET', key, '$.nums.n', '1').ok()
        env.expect('JSON.SET', key, '$.a.b.c', '"s"').ok()
        env.expect('JSON.GET', key).equal('{"open":{"p":{"q":1}},"nums":{"n":1},"a":{"b":{"c":"s"}}}')
