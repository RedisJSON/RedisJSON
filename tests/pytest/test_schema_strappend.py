from common import *


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def test_strappend_root(env):
    for key in _both_policies(env, '{"maxLength":3}'):
        env.expect('JSON.SET', key, '$', '""').ok()
        env.expect('JSON.STRAPPEND', key, '"a"').equal(1)
        env.expect('JSON.STRAPPEND', key, '.', '"b"').equal(2)
        env.expect('JSON.STRAPPEND', key, '$', '"c"').equal([3])
        for args in [(), ('.',), ('$',)]:
            env.expect('JSON.STRAPPEND', key, *args, '"d"').error().contains("Schema 'rule' failed at $:")
        env.expect('JSON.GET', key).equal('"abc"')


def test_strappend_unicode_length(env):
    # maxLength counts characters, while STRAPPEND returns the UTF-8 byte length.
    for key in _both_policies(env, '{"properties":{"name":{"maxLength":2}}}'):
        env.expect('JSON.SET', key, '$', '{"name":"a"}').ok()
        env.expect('JSON.STRAPPEND', key, '.name', r'"\u00e9"').equal(3)
        env.expect('JSON.STRAPPEND', key, '$.name', '"!"').error().contains("$['name']")
        env.expect('JSON.STRAPPEND', key, '$.name', '""').equal([3])


def test_strappend_atomic_recursive_failure(env):
    schema = '{"properties":{"nested":{"properties":{"name":{"maxLength":2}}}}}'
    doc = '{"name":"a","nested":{"name":"ab"}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('EXPIRE', key, 600).true()
        expiry = env.cmd('PEXPIRETIME', key)
        env.expect('JSON.STRAPPEND', key, '$..name', '"!"').error().contains("$['nested']['name']")
        env.expect('JSON.GET', key).equal(doc)
        env.expect('PEXPIRETIME', key).equal(expiry)


def test_strappend_conditional_final_state(env):
    schema = '{"if":{"properties":{"a":{"const":"x!"}}},"then":{"properties":{"b":{"const":"y!"}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":"x","b":"y"}').ok()
        env.expect('JSON.STRAPPEND', key, '.a', '"!"').error().contains("Schema 'rule'")
        env.expect('JSON.STRAPPEND', key, '$.*', '"!"').equal([2, 2])
        env.expect('JSON.GET', key).equal('{"a":"x!","b":"y!"}')


def test_strappend_array_reply_order(env):
    for key in _both_policies(env, '{"items":{"maxLength":3}}'):
        env.expect('JSON.SET', key, '$', '["a",1,"bb"]').ok()
        env.expect('JSON.STRAPPEND', key, '$[2,1,0]', '"!"').equal([3, None, 2])
        env.expect('JSON.STRAPPEND', key, '$[*]', '"!"').error().contains('$[2]')
        env.expect('JSON.GET', key).equal('["a!",1,"bb!"]')


def test_strappend_existing_violation_and_noops(env):
    doc = '{"age":0,"name":"a"}'
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', doc).ok()
    _both_policies(env, '{"properties":{"age":{"minimum":1}}}')
    env.expect('JSON.STRAPPEND', 'strict:1', '$.age', '42').equal([None])
    env.expect('JSON.STRAPPEND', 'strict:1', '$.missing', '42').equal([])
    env.expect('JSON.STRAPPEND', 'strict:1', '$.name', '"!"').error().contains("$['age']")
    env.expect('JSON.GET', 'strict:1').equal(doc)
    env.expect('JSON.STRAPPEND', 'partial:1', '$.name', '"!"').equal([2])
    env.expect('JSON.GET', 'partial:1', '.name').equal('"a!"')


def test_strappend_existing_target_with_auto_create():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    for key in _both_policies(env, '{"properties":{"name":{"maxLength":2}}}'):
        env.expect('JSON.SET', key, '$', '{"name":"a"}').ok()
        env.expect('JSON.STRAPPEND', key, '$.name', '"!"').equal([2])
        env.expect('JSON.STRAPPEND', key, '$.name', '"!"').error().contains("$['name']")
        env.expect('JSON.GET', key).equal('{"name":"a!"}')


def test_strappend_repeated_paths(env):
    for key in _both_policies(env, '{"items":{"maxLength":3}}'):
        env.expect('JSON.SET', key, '$', '["a","bb"]').ok()
        # Each append fits on its own, but the second append to index 1 exceeds the limit.
        env.expect('JSON.STRAPPEND', key, '$[1,0,1]', '"!"').error().contains('$[1]')
        env.expect('JSON.GET', key).equal('["a","bb"]')
        env.expect('JSON.STRAPPEND', key, '$[0,1,0]', '"!"').equal([2, 3, 3])
        env.expect('JSON.GET', key).equal('["a!!","bb!"]')


def test_strappend_validates_only_final_string(env):
    for key in _both_policies(env, '{"properties":{"name":{"enum":["a","a!!"]}}}'):
        env.expect('JSON.SET', key, '$', '{"name":"a"}').ok()
        env.expect('JSON.STRAPPEND', key, '$["name","name"]', '"!"').equal([2, 3])
        env.expect('JSON.GET', key).equal('{"name":"a!!"}')


def test_strappend_mixed_and_repeated_creations():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"items":{"properties":{"profile":{"properties":{"name":{"maxLength":3}}}}}}'
    for key in _both_policies(env, schema):
        before = '[{"profile":{"name":"a"}},{},42]'
        env.expect('JSON.SET', key, '$', before).ok()
        path = '$[1,0,1].profile.name'
        env.expect('JSON.STRAPPEND', key, path, '"xy"').error().contains("$[1]['profile']['name']")
        env.expect('JSON.GET', key).equal(before)
        env.expect('JSON.STRAPPEND', key, path, '"!"').equal([1, 2, 2])
        env.expect('JSON.GET', key).equal('[{"profile":{"name":"a!"}},{"profile":{"name":"!!"}},42]')


def test_strappend_creation_checks_parent_size():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    for key in _both_policies(env, '{"maxProperties":1}'):
        env.expect('JSON.SET', key, '$', '{}').ok()
        env.expect('JSON.STRAPPEND', key, '.name', '"abc"').equal(3)
        env.expect('JSON.STRAPPEND', key, '$.profile.city', '"x"').error().contains("Schema 'rule' failed at $:")
        env.expect('JSON.GET', key).equal('{"name":"abc"}')


def test_strappend_creation_conditional_final_state():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"if":{"properties":{"a":{"properties":{"s":{"const":"x!"}}}}},"then":{"properties":{"b":{"required":["s"]}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{"s":"x"},"b":{}}').ok()
        env.expect('JSON.STRAPPEND', key, '$.a.s', '"!"').error().contains("Schema 'rule'")
        env.expect('JSON.STRAPPEND', key, '$["a","b"].s', '"!"').equal([2, 1])
        env.expect('JSON.GET', key).equal('{"a":{"s":"x!"},"b":{"s":"!"}}')


def test_strappend_overlapping_creations():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"properties":{"a":{"properties":{"a":{"properties":{"b":{"maxLength":1}}}}}}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"a":{}}').ok()
        env.expect('JSON.STRAPPEND', key, '$..a.a.b', '"xx"').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('{"a":{}}')
        env.expect('JSON.STRAPPEND', key, '$..a.a.b', '"x"').equal([1, 1])
        env.expect('JSON.GET', key, '$.a.a.b').equal('["x"]')
        env.expect('JSON.GET', key, '$.a.a.a.b').equal('["x"]')
