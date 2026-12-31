from common import *


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'rule', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'rule', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def test_toggle_conditional(env):
    schema = '{"if":{"properties":{"active":{"const":true}}},"then":{"required":["email"]}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', '{"active":false}').ok()
        env.expect('JSON.TOGGLE', key, '.active').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key, '.active').equal('false')
        env.expect('JSON.SET', key, '.email', '"a@example.com"').ok()
        env.expect('JSON.TOGGLE', key, '.active').equal('true')


def test_toggle_atomic_recursive_failure(env):
    schema = '{"properties":{"nested":{"properties":{"flag":{"const":true}}}}}'
    doc = '{"flag":false,"nested":{"flag":true}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('EXPIRE', key, 600).true()
        expiry = env.cmd('PEXPIRETIME', key)
        env.expect('JSON.TOGGLE', key, '$..flag').error().contains("$['nested']['flag']")
        env.expect('JSON.GET', key).equal(doc)
        env.expect('PEXPIRETIME', key).equal(expiry)


def test_toggle_final_state_and_mixed_types(env):
    for key in _both_policies(env, '{"enum":[[true,0,false],[false,0,true]]}'):
        env.expect('JSON.SET', key, '$', '[true,0,false]').ok()
        env.expect('JSON.TOGGLE', key, '$[0]').error().contains("Schema 'rule'")
        env.expect('JSON.TOGGLE', key, '$[*]').equal([0, None, 1])
        env.expect('JSON.GET', key).equal('[false,0,true]')


def test_toggle_repeated_paths(env):
    for key in _both_policies(env, '{"const":[true,false]}'):
        env.expect('JSON.SET', key, '$', '[true,false]').ok()
        env.expect('JSON.TOGGLE', key, '$[1,0,1,0]').equal([1, 0, 0, 1])
        env.expect('JSON.TOGGLE', key, '$[1,0,1,0,1]').error().contains("Schema 'rule'")
        env.expect('JSON.GET', key).equal('[true,false]')


def test_toggle_root(env):
    for key in _both_policies(env, '{"const":true}'):
        env.expect('JSON.SET', key, '$', 'true').ok()
        for path in ('$', '.'):
            env.expect('JSON.TOGGLE', key, path).error().contains("Schema 'rule' failed at $:")
            env.expect('JSON.GET', key).equal('true')


def test_toggle_root_replies(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '42').ok()
    for key in _both_policies(env, '{"type":"boolean"}'):
        env.expect('JSON.TOGGLE', key, '$').equal([None])
        env.expect('JSON.TOGGLE', key, '.').error().contains('not a bool')
        env.expect('JSON.GET', key).equal('42')
        env.expect('JSON.SET', key, '$', 'false').ok()
        env.expect('JSON.TOGGLE', key, '$').equal([1])
        env.expect('JSON.TOGGLE', key, '.').equal('false')
        env.expect('JSON.GET', key).equal('false')


def test_toggle_existing_violation_and_noops(env):
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', '{"old":0,"flag":true}').ok()
    _both_policies(env, '{"properties":{"old":{"minimum":1}}}')
    env.expect('JSON.TOGGLE', 'strict:1', '$.old').equal([None])
    env.expect('JSON.TOGGLE', 'strict:1', '$.missing').equal([])
    env.expect('JSON.TOGGLE', 'strict:1', '$.flag').error().contains("$['old']")
    env.expect('JSON.TOGGLE', 'partial:1', '$.flag').equal([0])
