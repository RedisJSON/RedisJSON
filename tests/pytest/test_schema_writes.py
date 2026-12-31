"""Cross-command invariants for schema enforcement."""
import json

from common import *


# Each command changes the same leaf. The expected parent distinguishes deletion
# from assigning JSON null. Use one hash tag for COPY and MSET in cluster runs.
_SOURCE = 'source:{writes}'
_WRITES = [
    ('SET', 1, ('2',), {'v': 2}),
    ('MSET', 1, ('2',), {'v': 2}),
    ('MERGE', {'x': 1}, ('{"y":2}',), {'v': {'x': 1, 'y': 2}}),
    ('COPY', 1, (), {'v': 2}),
    ('DEL', 1, (), {}),
    ('FORGET', 1, (), {}),
    ('CLEAR', [1, 2], (), {'v': []}),
    ('TOGGLE', True, (), {'v': False}),
    ('STRAPPEND', 'a', ('"b"',), {'v': 'ab'}),
    ('NUMINCRBY', 2, (3,), {'v': 5}),
    ('NUMMULTBY', 2, (3,), {'v': 6}),
    ('NUMPOWBY', 2, (3,), {'v': 8}),
    ('ARRAPPEND', [1, 2], ('3',), {'v': [1, 2, 3]}),
    ('ARRINSERT', [1, 2], (1, '3'), {'v': [1, 3, 2]}),
    ('ARRPOP', [1, 2], (0,), {'v': [2]}),
    ('ARRTRIM', [1, 2], (0, 0), {'v': [1]}),
]


def _write(command, key, args, path='$.p.v'):
    if command == 'COPY':
        return ('JSON.COPY', _SOURCE, '$', key, path)
    return ('JSON.' + command, key, path, *args)


def _seed(env, key, value):
    env.expect('JSON.SET', key, '$', json.dumps({'p': {'v': value}, 'legacy': 0})).ok()
    env.expect('EXPIRE', key, 600).true()
    return env.cmd('PEXPIRETIME', key)


def _reject(env, command, key, args, schema, path='$.p.v'):
    before = env.cmd('JSON.GET', key)
    expiry = env.cmd('PEXPIRETIME', key)
    env.expect(*_write(command, key, args, path)).error().contains(f"Schema '{schema}'")
    env.expect('JSON.GET', key).equal(before)
    env.expect('PEXPIRETIME', key).equal(expiry)


def test_schema_writes_match_unbound_replies_and_final_documents(env):
    env.expect('JSON.SET', _SOURCE, '$', '2').ok()
    for command, value, args, expected in _WRITES:
        # Only the initial and final objects are legal.
        schema = {'properties': {'p': {'enum': [{'v': value}, expected]}}}
        prefix = command + ':'
        env.expect('JSON.SCHEMA.CREATE', command, json.dumps(schema), 'PREFIX', 1, prefix).ok()
        env.expect('JSON.SCHEMA.BIND', command, 'PREFIX', 1, 'strict:' + prefix, 'POLICY', 'ALWAYS').ok()
        control = 'control:{writes}'
        _seed(env, control, value)
        reply = env.cmd(*_write(command, control, args))
        for policy in ('', 'strict:'):
            key = policy + prefix + '{writes}'
            expiry = _seed(env, key, value)
            env.expect(*_write(command, key, args)).equal(reply)
            env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'p': expected, 'legacy': 0})
            env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
            env.expect('PEXPIRETIME', key).equal(expiry)
    env.expect('JSON.GET', _SOURCE).equal('2')


def test_schema_writes_reject_changed_ancestor_under_overlapping_prefixes(env):
    env.expect('JSON.SET', _SOURCE, '$', '2').ok()
    env.expect('JSON.SCHEMA.CREATE', 'base', '{"required":["p"]}', 'PREFIX', 1, 'doc:').ok()
    for command, value, args, _ in _WRITES:
        schema = {'properties': {'p': {'const': {'v': value}}}}
        prefix = 'doc:' + command + ':'
        env.expect('JSON.SCHEMA.CREATE', command, json.dumps(schema), 'PREFIX', 1, prefix).ok()
        for policy in ('MODIFIED_ONLY', 'ALWAYS'):
            key = prefix + policy + ':{writes}'
            env.expect('JSON.SCHEMA.BIND', command, 'PREFIX', 1, prefix, 'POLICY', policy).ok()
            _seed(env, key, value)
            _reject(env, command, key, args, command)
            env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
    env.expect('JSON.GET', _SOURCE).equal('2')


def test_schema_writes_rebinding_changes_enforcement_on_existing_documents(env):
    env.expect('JSON.SET', _SOURCE, '$', '2').ok()
    env.expect('JSON.SCHEMA.CREATE', 'legacy', '{"properties":{"legacy":{"minimum":1}}}').ok()
    for command, value, args, expected in _WRITES:
        prefix = command + ':'
        key = prefix + '{writes}'
        expiry = _seed(env, key, value)
        env.expect('JSON.SCHEMA.BIND', 'legacy', 'PREFIX', 1, prefix, 'POLICY', 'ALWAYS').ok()
        _reject(env, command, key, args, 'legacy')
        env.expect('JSON.SCHEMA.BIND', 'legacy', 'PREFIX', 1, prefix).ok()
        env.cmd(*_write(command, key, args))
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), {'p': expected, 'legacy': 0})
        errors = env.cmd('JSON.SCHEMA.VALIDATE', key)
        env.assertEqual([e[:2] for e in errors], [['legacy', "$['legacy']"]])
        env.expect('PEXPIRETIME', key).equal(expiry)


def test_schema_writes_reject_last_of_many_targets_atomically(env):
    env.expect('JSON.SET', _SOURCE, '$', '2').ok()
    # Exceed the inline plan capacity. Only the last target is constrained.
    names = ['k' + str(i) for i in range(8)]
    path = '$' + json.dumps(names) + '.v'
    for command, value, args, expected in _WRITES:
        schema = {'properties': {names[-1]: {'const': {'v': value}}}}
        prefix = command + ':'
        env.expect('JSON.SCHEMA.CREATE', command, json.dumps(schema), 'PREFIX', 1, prefix).ok()
        env.expect('JSON.SCHEMA.BIND', command, 'PREFIX', 1, 'strict:' + prefix, 'POLICY', 'ALWAYS').ok()
        doc = json.dumps({name: {'v': value} for name in names})
        for policy in ('', 'strict:'):
            key = policy + prefix + '{writes}'
            env.expect('JSON.SET', key, '$', doc).ok()
            env.expect('EXPIRE', key, 600).true()
            _reject(env, command, key, args, command, path)
            env.expect('JSON.SCHEMA.VALIDATE', key).equal([])
        control = 'control:{writes}'
        env.expect('JSON.SET', control, '$', doc).ok()
        env.cmd(*_write(command, control, args, path))
        env.assertEqual(json.loads(env.cmd('JSON.GET', control)), {name: expected for name in names})
