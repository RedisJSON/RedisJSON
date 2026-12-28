"""Differential tests of write-time schema enforcement against the reference `jsonschema` validator.

Each round binds a random schema to a key, then runs random writes against that key and against a
mirror key that no schema covers. The mirror shows what the write would produce. The contract:
  * a write whose result is valid is accepted, under both policies;
  * ALWAYS rejects any write that changes the document into an invalid one;
  * MODIFIED_ONLY never turns a valid document into an invalid one;
  * a rejected write leaves the key byte-identical (DUMP);
  * JSON.SCHEMA.VALIDATE reports violations exactly when the reference validator does.
Set SCHEMA_FUZZ_SEED to replay a failure and SCHEMA_FUZZ_ROUNDS to run longer.
"""
import json
import os
import random
import redis
from jsonschema import Draft202012Validator
from redis.exceptions import ResponseError
from common import *

SEED = int(os.environ.get('SCHEMA_FUZZ_SEED', random.randrange(1 << 32)))
ROUNDS = int(os.environ.get('SCHEMA_FUZZ_ROUNDS', 300))
WRITES_PER_ROUND = 8

SCALARS = [-1, 0, 1, 2, 3, 5, 7, 2.5, -0.5, 3.0, '', 'x', 'ab', 'abcd', 'é', '日本', True, False, None]
FIELDS = ['a', 'b', 'c']
SET_PATHS = ['$', '$.a', '$.b', '$.c', '$.z', '$.n', '$.n.a', '$.n.b', '$.n.n.a', '$.arr', '$.arr[0]',
             '$.arr[-1]', '$..a', '$.*', '$.n.*']
DEL_PATHS = ['$.a', '$.b', '$.z', '$.n', '$.n.a', '$.arr', '$.arr[0]', '$..a']
TOGGLE_PATHS = ['$.a', '$.b', '$..a', '$.n.b']
CLEAR_PATHS = ['$', '$.n', '$.arr', '$.a', '$..n']


def _dumps(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':'))


def _scalar_schema(r):
    s = {}
    kind = r.choice([None, 'integer', 'number', 'string', 'boolean', 'null', ['integer', 'null'], ['string', 'boolean']])
    if kind is not None:
        s['type'] = kind
    for keyword, chance, values in [('minimum', .3, [0, 1, 2.5]), ('maximum', .2, [3, 5]),
                                    ('exclusiveMinimum', .1, [0]), ('exclusiveMaximum', .1, [7]),
                                    ('multipleOf', .15, [2, 0.5]), ('minLength', .2, [1, 2]),
                                    ('maxLength', .2, [1, 2]), ('const', .05, SCALARS)]:
        if r.random() < chance:
            s[keyword] = r.choice(values)
    if r.random() < .1:
        s['enum'] = r.sample(SCALARS, 4)
    return s


def _array_schema(r):
    s = {'type': 'array'} if r.random() < .7 else {}
    if r.random() < .6:
        s['items'] = _scalar_schema(r)
    if r.random() < .3:
        s['minItems'] = r.choice([1, 2])
    if r.random() < .3:
        s['maxItems'] = r.choice([2, 3])
    return s


def _object_schema(r, depth):
    s = {'type': 'object'} if r.random() < .7 else {}
    properties = {field: _scalar_schema(r) for field in r.sample(FIELDS, r.randint(0, 3))}
    if depth < 2 and r.random() < .6:
        properties['n'] = r.choice([_object_schema(r, depth + 1), {'$ref': '#'}, {'$ref': '#/$defs/node'}])
    if r.random() < .5:
        properties['arr'] = _array_schema(r)
    if properties:
        s['properties'] = properties
    if r.random() < .4:
        s['required'] = r.sample(FIELDS + ['n', 'arr'], r.randint(1, 2))
    roll = r.random()
    if roll < .15:
        s['additionalProperties'] = False
    elif roll < .3:
        s['additionalProperties'] = _scalar_schema(r)
    if r.random() < .15:
        s['minProperties'] = r.choice([1, 2])
    if r.random() < .15:
        s['maxProperties'] = r.choice([2, 3, 4])
    if r.random() < .3:
        field = r.choice(FIELDS)
        s['if'] = {'properties': {field: {'const': r.choice(SCALARS)}}, 'required': [field]}
        s['then'] = r.choice([{'required': [r.choice(FIELDS)]}, {'properties': {r.choice(FIELDS): _scalar_schema(r)}}])
        if r.random() < .5:
            s['else'] = {'properties': {r.choice(FIELDS): _scalar_schema(r)}}
    return s


def _schema(r):
    s = _object_schema(r, 0)
    s['$defs'] = {'node': {'type': 'object', 'properties': {'a': _scalar_schema(r), 'n': {'$ref': '#/$defs/node'}}}}
    return s


def _doc(r, depth=0):
    d = {field: r.choice(SCALARS) for field in FIELDS + ['z'] if r.random() < .6}
    if depth < 2 and r.random() < .5:
        d['n'] = _doc(r, depth + 1)
    if r.random() < .5:
        d['arr'] = [r.choice(SCALARS) for _ in range(r.randint(0, 3))]
    return d


def _value(r):
    roll = r.random()
    if roll < .15:
        return _doc(r, 1)
    if roll < .25:
        return [r.choice(SCALARS) for _ in range(r.randint(0, 3))]
    return r.choice(SCALARS)


def _write(r, key, src):
    """Return (command, source value for JSON.COPY or None)."""
    kind = r.choices(['set', 'del', 'toggle', 'clear', 'copy'], [5, 2, 1, 1, 1])[0]
    if kind == 'set':
        path = r.choice(SET_PATHS)
        value = _doc(r) if path == '$' and r.random() < .9 else _value(r)
        return ['JSON.SET', key, path, _dumps(value), *r.choice([[], [], ['NX'], ['XX']])], None
    if kind == 'del':
        return ['JSON.DEL', key, r.choice(DEL_PATHS)], None
    if kind == 'toggle':
        return ['JSON.TOGGLE', key, r.choice(TOGGLE_PATHS)], None
    if kind == 'clear':
        return ['JSON.CLEAR', key, r.choice(CLEAR_PATHS)], None
    return ['JSON.COPY', src, '$', key, r.choice(SET_PATHS)], _value(r)


def _run(conn, args):
    try:
        return conn.execute_command(*args), None
    except ResponseError as e:
        return None, str(e)


def _get(conn, key):
    raw = conn.execute_command('JSON.GET', key)
    return None if raw is None else json.loads(raw)


def test_schema_policies_match_reference_validator(env):
    r = random.Random(SEED)
    # DUMP payloads are binary, so this connection does not decode replies.
    params = env.getConnection().connection_pool.connection_kwargs
    conn = redis.Redis(host=params['host'], port=params['port'])
    failures, outcomes = [], {'accepted': 0, 'rejected': 0, 'errors': 0}
    for round_ in range(ROUNDS):
        schema, policy = _schema(r), r.choice(['ALWAYS', 'MODIFIED_ONLY'])
        oracle = Draft202012Validator(schema)
        tag = f'{{{round_}}}'
        key, mirror, src, name = f'p:{tag}:k', f'm:{tag}:k', f's:{tag}:k', f'fuzz{round_}'
        start = _dumps(_doc(r))
        conn.execute_command('JSON.SET', key, '$', start)
        conn.execute_command('JSON.SET', mirror, '$', start)
        conn.execute_command('JSON.SCHEMA.CREATE', name, _dumps(schema), 'PREFIX', 1, f'p:{tag}:', 'POLICY', policy)

        for step in range(WRITES_PER_ROUND):
            write, source = _write(r, key, src)
            if source is not None:
                conn.execute_command('JSON.SET', src, '$', _dumps(source))
            before, before_dump = _get(conn, key), conn.execute_command('DUMP', key)
            mirror_write = [mirror if arg == key else arg for arg in write]
            mirror_reply, mirror_error = _run(conn, mirror_write)
            reply, error = _run(conn, write)
            result = _get(conn, mirror)
            context = f'seed={SEED} round={round_} step={step} policy={policy}\n  schema={_dumps(schema)}\n' \
                      f'  before={_dumps(before)}\n  write={write[2:]} source={source}\n  result={_dumps(result)}'

            if error is not None and error.startswith(f"Schema '{name}' failed"):
                outcomes['rejected'] += 1
                if conn.execute_command('DUMP', key) != before_dump:
                    failures.append(f'rejected write changed the key: {error}\n{context}')
                # result None: the write deletes the key (JSON.DEL of the last member), which leaves no document.
                if mirror_error is None and result is not None and result != before and oracle.is_valid(result):
                    failures.append(f'rejected a write whose result is valid: {error}\n{context}')
                conn.execute_command('JSON.SET', mirror, '$', _dumps(before))
            elif error is not None or mirror_error is not None:
                outcomes['errors'] += 1
                if error != mirror_error:
                    failures.append(f'error differs from the mirror: {error!r} vs {mirror_error!r}\n{context}')
            else:
                outcomes['accepted'] += 1
                after = _get(conn, key)
                if reply != mirror_reply or after != result:
                    failures.append(f'accepted write differs from the mirror: {reply!r} vs {mirror_reply!r}\n{context}')
                elif after is not None and after != before and not oracle.is_valid(after):
                    if policy == 'ALWAYS':
                        failures.append(f'ALWAYS accepted an invalid result\n{context}')
                    elif oracle.is_valid(before):
                        failures.append(f'MODIFIED_ONLY made a valid document invalid\n{context}')

            current = _get(conn, key)
            if current is None:  # JSON.DEL of the last member deletes the key
                break
            reported = conn.execute_command('JSON.SCHEMA.VALIDATE', key)
            if (reported == []) != oracle.is_valid(current):
                failures.append(f'VALIDATE says {reported} for {_dumps(current)}\n{context}')
            if len(failures) >= 5:
                break
        conn.execute_command('JSON.SCHEMA.DEL', name)
        conn.execute_command('DEL', key, mirror, src)
        if len(failures) >= 5:
            break
    env.debugPrint(f'seed={SEED} {outcomes}', force=True)
    env.assertEqual(failures, [], message=f'seed={SEED}')
