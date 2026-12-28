from common import *


OPS = ('JSON.NUMINCRBY', 'JSON.NUMMULTBY', 'JSON.NUMPOWBY')


def _both_policies(env, schema):
    env.expect('JSON.SCHEMA.CREATE', 'limit', schema, 'PREFIX', 1, 'partial:').ok()
    env.expect('JSON.SCHEMA.BIND', 'limit', 'PREFIX', 1, 'strict:', 'POLICY', 'ALWAYS').ok()
    return ('partial:1', 'strict:1')


def test_num_op_root(env):
    for key in _both_policies(env, '{"maximum":4}'):
        for cmd in OPS:
            env.expect('JSON.SET', key, '$', '2').ok()
            env.expect(cmd, key, '.', 2).equal('4')
            env.expect(cmd, key, '$', 2).error().contains("Schema 'limit' failed at $:")
            env.expect('JSON.GET', key).equal('4')


def test_num_op_rejects_all_matches_atomically(env):
    schema = '{"properties":{"nested":{"properties":{"n":{"maximum":4}}}}}'
    doc = '{"n":2,"nested":{"n":3}}'
    for key in _both_policies(env, schema):
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('EXPIRE', key, 600).true()
        expiry = env.cmd('PEXPIRETIME', key)
        for cmd in OPS:
            env.expect(cmd, key, '$..n', 2).error().contains("$['nested']['n']")
            env.expect('JSON.GET', key).equal(doc)
            env.expect('PEXPIRETIME', key).equal(expiry)


def test_num_op_repeated_paths_and_reply_order():
    for protocol in (2, 3):
        env = Env(protocol=protocol, decodeResponses=True)
        for key in _both_policies(env, '{"properties":{"n":{"maximum":16}}}'):
            for cmd, final in zip(OPS, (6, 8, 16)):
                env.expect('JSON.SET', key, '$', '{"n":2,"s":"skip"}').ok()
                path = '$["n","s","n"]'
                reply = [4, None, final] if protocol == 3 else f'[4,null,{final}]'
                env.expect(cmd, key, path, 2).equal(reply)
                env.expect('JSON.GET', key, '.n').equal(str(final))
                env.expect('JSON.SET', key, '.n', '2').ok()
                # The first result is legal, the second crosses the limit.
                env.expect(cmd, key, path, 8 if cmd != 'JSON.NUMPOWBY' else 3).error().contains("$['n']")
                env.expect('JSON.GET', key, '.n').equal('2')


def test_num_op_existing_violation_and_noops(env):
    doc = '{"age":-1,"n":2,"s":"skip"}'
    for key in ('partial:1', 'strict:1'):
        env.expect('JSON.SET', key, '$', doc).ok()
    _both_policies(env, '{"properties":{"age":{"minimum":0}}}')
    for cmd in OPS:
        env.expect(cmd, 'strict:1', '$.s', 2).equal('[null]')
        env.expect(cmd, 'strict:1', '$.n', 2).error().contains("$['age']")
        env.expect('JSON.GET', 'strict:1').equal(doc)
        env.expect('JSON.SET', 'partial:1', '.n', '2').ok()
        env.expect(cmd, 'partial:1', '$.n', 2).equal('[4]')


def test_num_op_conditional_final_state(env):
    schema = '{"if":{"properties":{"a":{"const":4}}},"then":{"properties":{"b":{"const":4}}}}'
    for key in _both_policies(env, schema):
        for cmd in OPS:
            env.expect('JSON.SET', key, '$', '{"a":2,"b":2}').ok()
            env.expect(cmd, key, '$.a', 2).error().contains("Schema 'limit'")
            env.expect(cmd, key, '$.*', 2).equal('[4,4]')


def test_num_op_deep_creation_and_repeated_hits():
    env = Env(moduleArgs='json-auto-create-deep-paths yes', noDefaultModuleArgs=True)
    schema = '{"additionalProperties":{"properties":{"stats":{"properties":{"n":{"maximum":5}}}}}}'
    for key in _both_policies(env, schema):
        original = '{"a":{"stats":{"n":1}},"b":{}}'
        env.expect('JSON.SET', key, '$', original).ok()
        for cmd in OPS[1:]:
            env.expect(cmd, key, '$.b.stats.n', 2).equal('[]')
        path = '$["b","a","b"].stats.n'
        env.expect(OPS[0], key, path, 3).error().contains("Schema 'limit'")
        env.expect('JSON.GET', key).equal(original)
        env.expect(OPS[0], key, path, 2).equal('[2,3,4]')
        env.expect('JSON.GET', key, '$.*.stats.n').equal('[3,4]')


def test_num_op_checks_stored_fp32_value(env):
    # 1.1 is rounded up when stored in a packed FP32 array.
    for key in _both_policies(env, '{"items":{"maximum":1.1}}'):
        env.expect('JSON.SET', key, '$', '[1.0,0.5]', 'FPHA', 'FP32').ok()
        before = env.cmd('JSON.GET', key)
        env.expect(OPS[0], key, '$[0]', '0.1').error().contains('$[0]')
        env.expect('JSON.GET', key).equal(before)


def test_num_op_packed_matches_unbound_writes(env):
    for key in _both_policies(env, '{"items":{"type":"number"}}'):
        for data, options, path, ops in [
            ('[120,1,3]', [], '$[1,0,1]', [(OPS[0], 150), (OPS[1], -1), (OPS[0], '0.1')]),
            ('[2,3,1]', [], '$[2,0,1,0]', [(OPS[2], 3), (OPS[0], 2)]),
            ('[0.5,1.0,2.0]', ['FPHA', 'FP32'], '$[2,0,2]', [(OPS[0], '0.1'), (OPS[1], '1.2')]),
            ('[65000.0,1.0,2.0]', ['FPHA', 'FP16'], '$[1,0,1]', [(OPS[1], '1.1'), (OPS[0], '0.1')]),
            ('[1.0]', ['FPHA', 'BF16'], '$[0,0]', [(OPS[0], '0.1')]),
        ]:
            for target in ('reference', key):
                env.expect('JSON.SET', target, '$', data, *options).ok()
            for cmd, operand in ops:
                expected = env.cmd(cmd, 'reference', path, operand)
                env.expect(cmd, key, path, operand).equal(expected)
                env.expect('JSON.GET', key).equal(env.cmd('JSON.GET', 'reference'))
