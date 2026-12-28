import json
from common import *

DIALECT = 'https://json-schema.org/draft/2020-12/schema'

# Draft 2020-12 keywords outside the Phase 1 allowlist, each with a value of the right type.
UNSUPPORTED = {
    'allOf': [{}], 'anyOf': [{}], 'oneOf': [{}], 'not': {}, 'pattern': 'x', 'format': 'email',
    'patternProperties': {}, 'propertyNames': {}, 'prefixItems': [{}], 'contains': {},
    'minContains': 1, 'maxContains': 1, 'uniqueItems': True, 'dependentRequired': {},
    'dependentSchemas': {}, 'unevaluatedProperties': True, 'unevaluatedItems': True,
    '$id': 'urn:x', '$anchor': 'a', '$dynamicRef': '#a', '$dynamicAnchor': 'a', '$vocabulary': {},
    '$comment': 'x', 'default': 1, 'examples': [1], 'readOnly': True, 'writeOnly': True,
    'deprecated': True, 'contentEncoding': 'base64', 'contentMediaType': 'text/plain',
    'dependencies': {}, 'definitions': {},
}

# Every position that holds a subschema, as the JSON pointer of that position and a wrapper.
POSITIONS = [
    ('#', lambda s: s),
    ('#/properties/a', lambda s: {'properties': {'a': s}}),
    ('#/items', lambda s: {'items': s}),
    ('#/additionalProperties', lambda s: {'additionalProperties': s}),
    ('#/$defs/d', lambda s: {'$defs': {'d': s}}),
    ('#/if', lambda s: {'if': s}),
    ('#/then', lambda s: {'if': True, 'then': s}),
    ('#/else', lambda s: {'if': True, 'else': s}),
    ('#/properties/a/items/properties/b', lambda s: {'properties': {'a': {'items': {'properties': {'b': s}}}}}),
]


def test_schema_rejects_unsupported_keywords_at_every_position(env):
    for keyword, value in UNSUPPORTED.items():
        for pointer, wrap in POSITIONS:
            env.expect('JSON.SCHEMA.CREATE', 's', json.dumps(wrap({keyword: value}))).error().contains(
                f'Unsupported schema keyword at {pointer}/{keyword}')
    env.expect('JSON.SCHEMA.LIST').equal([])


def test_schema_accepts_only_the_2020_12_dialect(env):
    env.expect('JSON.SCHEMA.CREATE', 'root', json.dumps({'$schema': DIALECT})).ok()
    env.expect('JSON.SCHEMA.CREATE', 'nested', json.dumps({'properties': {'a': {'$schema': DIALECT}}})).ok()
    for dialect in [DIALECT + '#', DIALECT.replace('https', 'http'), 'https://json-schema.org/draft/2019-09/schema',
                    'http://json-schema.org/draft-07/schema#', 'http://json-schema.org/draft-04/schema#', '']:
        env.expect('JSON.SCHEMA.CREATE', 'bad', json.dumps({'$schema': dialect})).error().contains(
            'Unsupported schema dialect at #/$schema')
        env.expect('JSON.SCHEMA.CREATE', 'bad', json.dumps({'properties': {'a': {'$schema': dialect}}})).error().contains(
            'Unsupported schema dialect at #/properties/a/$schema')
    env.expect('JSON.SCHEMA.GET', 'bad').equal(None)


def test_schema_refs_must_resolve_locally(env):
    cases = [
        ({'$ref': 'https://example.com/s.json'}, 'Unsupported schema keyword at #/$ref'),
        ({'$ref': 'other.json#/x'}, 'Unsupported schema keyword at #/$ref'),
        ({'$ref': '#/$defs/missing'}, 'Invalid schema at #/$ref: unresolved local schema reference'),
        ({'$ref': '#/properties'}, 'Invalid schema at #/$ref: unresolved local schema reference'),
        ({'$ref': 1}, 'Invalid schema at #/$ref: expected a local reference'),
        ({'$defs': {'a': {'$ref': '#/$defs/b'}, 'b': {'$ref': '#/$defs/a'}}, '$ref': '#/$defs/a'},
         'reference cycle without a child step'),
        ({'$ref': '#'}, 'reference cycle without a child step'),
        ({'$defs': {'d': {'$ref': '#/$defs/d'}}, 'properties': {'a': {'$ref': '#/$defs/d'}}},
         'reference cycle without a child step'),
    ]
    with TimeLimit(10):
        for definition, error in cases:
            env.expect('JSON.SCHEMA.CREATE', 's', json.dumps(definition)).error().contains(error)
    env.expect('JSON.SCHEMA.LIST').equal([])


def test_schema_invalid_keyword_values_fail_at_create(env):
    cases = [
        ('{"minimum":"x"}', 'Invalid schema at #/minimum'),
        ('{"required":{}}', 'Invalid schema at #/required'),
        ('{"minItems":-1}', 'Invalid schema at #/minItems'),
        ('{"multipleOf":0}', 'Invalid schema at #/multipleOf'),
        ('{"properties":[]}', 'Invalid schema at #/properties'),
        ('{"items":[{}]}', 'Invalid schema at #/items'),
        ('{"type":[]}', 'Invalid schema at #/type'),
        ('{"properties":{"a":{"maxLength":1.5}}}', 'Invalid schema at #/properties/a/maxLength'),
        ('"str"', 'Invalid schema at #: '),
        ('1', 'Invalid schema at #: '),
        ('null', 'Invalid schema at #: '),
        ('[]', 'Invalid schema at #: '),
        ('{', 'Invalid schema JSON'),
        ('', 'Invalid schema JSON'),
    ]
    for definition, error in cases:
        env.expect('JSON.SCHEMA.CREATE', 's', definition).error().contains(error)
    env.expect('JSON.SCHEMA.LIST').equal([])


def test_schema_boolean_schemas(env):
    env.expect('JSON.SCHEMA.CREATE', 'any', 'true', 'PREFIX', 1, 't:').ok()
    env.expect('JSON.SET', 't:1', '$', '[1,"x",null]').ok()
    env.expect('JSON.SCHEMA.CREATE', 'none', 'false', 'PREFIX', 1, 'f:').ok()
    env.expect('JSON.SET', 'f:1', '$', '{}').error().contains("Schema 'none' failed at $:")
    env.expect('EXISTS', 'f:1').equal(0)

    # A false subschema forbids writing that member. Unrelated writes and deletion stay allowed.
    env.expect('JSON.SET', 'n:1', '$', '{"secret":1,"a":1}').ok()
    env.expect('JSON.SCHEMA.CREATE', 'nested', '{"properties":{"secret":false}}', 'PREFIX', 1, 'n:').ok()
    env.expect('JSON.SET', 'n:1', '$.a', '2').ok()
    env.expect('JSON.SET', 'n:1', '$.secret', '2').error().contains("Schema 'nested' failed at $['secret']")
    env.expect('JSON.DEL', 'n:1', '$.secret').equal(1)
    env.expect('JSON.SET', 'n:1', '$.secret', '1').error().contains("Schema 'nested' failed at $['secret']")
    env.expect('JSON.GET', 'n:1').equal('{"a":2}')


def test_schema_names(env):
    env.expect('JSON.SCHEMA.CREATE', b'\xff', 'true').error().contains('UTF-8')
    env.expect('JSON.SCHEMA.CREATE', 'Case', 'true').ok()
    env.expect('JSON.SCHEMA.CREATE', 'case', 'false').ok()
    env.expect('JSON.SCHEMA.GET', 'Case').equal('true')
    env.expect('JSON.SCHEMA.GET', 'case').equal('false')
    long_name = 'n' * 65536
    env.expect('JSON.SCHEMA.CREATE', long_name, '{"type":"object"}', 'PREFIX', 1, 'l:').ok()
    env.expect('JSON.SET', 'l:1', '$', '1').error().contains(f"Schema '{long_name}' failed at $")
    env.assertEqual(sorted(env.cmd('JSON.SCHEMA.LIST')), sorted(['Case', 'case', long_name]))


def test_schema_prefix_block_parsing(env):
    env.expect('JSON.SCHEMA.CREATE', 'bound', 'true').ok()
    bad_blocks = [
        ('PREFIX', 0), ('PREFIX', -1, 'a:'), ('PREFIX', 'x', 'a:'), ('PREFIX', 2, 'a:'),
        ('PREFIXES', 1, 'a:'), ('PREFIX', 1, 'a:', 'POLICY'), ('PREFIX', 1, 'a:', 'POLICY', 'NEVER'),
        ('PREFIX', 1, 'a:', 'POLICY', 'ALWAYS', 'extra'), ('PREFIX', 1, 'a:', 'EXTRA', 'ALWAYS'),
    ]
    for block in bad_blocks:
        env.expect('JSON.SCHEMA.CREATE', 'new', 'true', *block).error()
        env.expect('JSON.SCHEMA.BIND', 'bound', *block).error()
    env.expect('JSON.SCHEMA.UNBIND', 'bound', 'PREFIX', 1, 'a:', 'POLICY', 'ALWAYS').error().contains('syntax error')
    env.expect('JSON.SCHEMA.LIST').equal(['bound'])
    env.expect('JSON.SCHEMA.BINDS', 'bound').equal([])

    # A repeated prefix collapses into one binding; policy tokens ignore case.
    env.expect('JSON.SCHEMA.CREATE', 'dup', 'true', 'PREFIX', 2, 'a:', 'a:', 'policy', 'always').ok()
    env.expect('JSON.SCHEMA.BINDS', 'dup').equal([['a:', 'ALWAYS']])
    env.expect('JSON.SCHEMA.BIND', 'dup', 'PREFIX', 1, 'a:', 'POLICY', 'Modified_Only').ok()
    env.expect('JSON.SCHEMA.BINDS', 'dup').equal([['a:', 'MODIFIED_ONLY']])


def test_schema_del_then_create_same_name(env):
    # There is no in-place replace. DEL then CREATE leaves a window where writes are not
    # validated, the new schema starts without bindings, and nothing rechecks old documents.
    env.expect('JSON.SCHEMA.CREATE', 'adult', '{"properties":{"age":{"minimum":18}}}', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SET', 'user:1', '$', '{"age":30,"name":"a"}').ok()
    env.expect('JSON.SCHEMA.DEL', 'adult').ok()
    env.expect('JSON.SET', 'user:1', '$.age', '1').ok()

    env.expect('JSON.SCHEMA.CREATE', 'adult', '{"properties":{"age":{"minimum":21}}}').ok()
    env.expect('JSON.SCHEMA.BINDS', 'adult').equal([])
    env.expect('JSON.SET', 'user:2', '$', '{"age":1}').ok()

    env.expect('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'user:').ok()
    env.expect('JSON.SET', 'user:3', '$', '{"age":20}').error().contains('20 is less than the minimum of 21')
    for key in ['user:1', 'user:2']:
        env.assertEqual([v[0] for v in env.cmd('JSON.SCHEMA.VALIDATE', key)], ['adult'], message=key)
    # MODIFIED_ONLY: an unrelated field still updates; the invalid one must be fixed to change.
    env.expect('JSON.SET', 'user:1', '$.name', '"b"').ok()
    env.expect('JSON.SET', 'user:1', '$.age', '19').error().contains("Schema 'adult' failed at $['age']")
    env.expect('JSON.SET', 'user:1', '$.age', '21').ok()
    env.expect('JSON.SCHEMA.VALIDATE', 'user:1').equal([])
