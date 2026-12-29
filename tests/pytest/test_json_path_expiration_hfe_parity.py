"""JSON path expiration compared with hash field expiration, beyond single commands (MOD-21964).

The feature aims to behave like hash field expiration, so wherever a hash equivalent exists these
tests run it next to the JSON command and expect the same result. They cover the examples in the
feature spec, commands on expired members, transactions, atomic slot migration, failover, and nested
documents, which hashes do not have and which are checked against a small model instead. They also
cover the module's own setting for background removal, and the error on a Redis without the feature.
"""

import json
import random
from time import sleep, time

from redis.exceptions import ResponseError
from RLTest import Env

from common import TimeLimit, server_version_is_at_least
from test_llapi import _new_env as _env_with_c_api


FUTURE = 4102444800000
# Expired members are removed only when a command touches their key.
TIME_PERCENT = 'json-active-expire-time-percent'
LAZY_ONLY = f'{TIME_PERCENT} 0'


def _env(**kwargs):
    env = Env(decodeResponses=True, **kwargs)
    env.skipOnVersionSmaller('8.6')
    return env


# --- Spec walkthrough ---------------------------------------------------------------------------


def _expect_both(env, json_command, hash_command, reply):
    env.expect(*json_command).equal(reply)
    env.expect(*hash_command).equal(reply)


def _expect_both_near(env, json_command, hash_command, reply, tolerance):
    """Remaining times count down between commands, so a positive reply may be a little lower."""
    for command in (json_command, hash_command):
        actual = env.cmd(*command)
        env.assertEqual(len(actual), len(reply), message=command)
        for got, expected in zip(actual, reply):
            low = expected - tolerance if expected > 0 else expected
            env.assertTrue(low <= got <= expected, message=f'{command}: {actual}, expected about {reply}')


def test_spec_ttl_examples_match_hash():
    env = _env()
    env.cmd('HSET', 'hash', 'id', 42, 'token', 'abc')
    env.expect('JSON.SET', 'doc', '$', '{"id":42,"auth":{"token":"abc"}}').ok()
    token, field = ('PATHS', 1, '$.auth.token'), ('FIELDS', 1, 'token')

    _expect_both(env, ('JSON.EXPIRE', 'doc', 600, 'NX', 'PATHS', 3, '$.auth.token', '$.auth.token', '$.missing'),
                 ('HEXPIRE', 'hash', 600, 'NX', 'FIELDS', 3, 'token', 'token', 'missing'), [1, 0, -2])
    _expect_both_near(env, ('JSON.TTL', 'doc', 'PATHS', 3, '$.auth.token', '$.id', '$.missing'),
                      ('HTTL', 'hash', 'FIELDS', 3, 'token', 'id', 'missing'), [600, -1, -2], tolerance=30)

    _expect_both(env, ('JSON.EXPIREAT', 'doc', FUTURE // 1000, 'XX', *token),
                 ('HEXPIREAT', 'hash', FUTURE // 1000, 'XX', *field), [1])
    _expect_both(env, ('JSON.PEXPIREAT', 'doc', FUTURE + 1, 'GT', *token),
                 ('HPEXPIREAT', 'hash', FUTURE + 1, 'GT', *field), [1])
    # Seconds round up.
    _expect_both(env, ('JSON.EXPIRETIME', 'doc', *token), ('HEXPIRETIME', 'hash', *field), [FUTURE // 1000 + 1])
    _expect_both(env, ('JSON.PEXPIRETIME', 'doc', *token), ('HPEXPIRETIME', 'hash', *field), [FUTURE + 1])
    _expect_both(env, ('JSON.PERSIST', 'doc', 'PATHS', 2, '$.auth.token', '$.auth.token'),
                 ('HPERSIST', 'hash', 'FIELDS', 2, 'token', 'token'), [1, -1])

    # An unsupported path rejects the whole command, before the valid path is touched.
    env.expect('JSON.EXPIRE', 'doc', 0, 'PATHS', 2, '$.id', '$.*').raiseError()
    env.expect('JSON.GET', 'doc').equal('{"id":42,"auth":{"token":"abc"}}')

    _expect_both(env, ('JSON.PEXPIRE', 'doc', 2000, 'LT', *token), ('HPEXPIRE', 'hash', 2000, 'LT', *field), [1])
    _expect_both_near(env, ('JSON.PTTL', 'doc', *token), ('HPTTL', 'hash', *field), [2000], tolerance=1500)
    sleep(2.1)
    env.expect('HGETALL', 'hash').equal({'id': '42'})
    env.expect('JSON.GET', 'doc').equal('{"id":42,"auth":{}}')


def test_spec_keyspace_notifications_match_hash():
    env = _env()
    if env.isCluster():
        env.skip()
    primary = env.getConnection()
    servers = {'primary': primary}
    if env.useSlaves:
        servers['replica'] = env.getSlaveConnection()
        # Until the first sync ends, the replica gets the keys as a snapshot, which publishes nothing.
        env.cmd('SET', 'synced', 1)
        env.expect('WAIT', 1, 30000).equal(1)
    keys = {'json': 'jpe:ksn', 'hash': 'hfe:ksn'}
    previous = {name: conn.config_get('notify-keyspace-events')['notify-keyspace-events']
                for name, conn in servers.items()}
    subscriptions = {}
    try:
        for name, conn in servers.items():
            conn.config_set('notify-keyspace-events', 'Kdhg')
            subscriptions[name] = conn.pubsub(ignore_subscribe_messages=True)
            subscriptions[name].subscribe(*[f'__keyspace@0__:{key}' for key in keys.values()])
            subscriptions[name].get_message(timeout=1)

        primary.execute_command('HSET', 'hfe:ksn', 'a', 1, 'b', 2)
        primary.execute_command('JSON.SET', 'jpe:ksn', '$', '{"a":1,"b":2}')
        for json_command, hash_command in [
            (('JSON.EXPIRE', 'jpe:ksn', 600, 'PATHS', 2, '$.a', '$.b'),
             ('HEXPIRE', 'hfe:ksn', 600, 'FIELDS', 2, 'a', 'b')),
            (('JSON.PERSIST', 'jpe:ksn', 'PATHS', 1, '$.a'), ('HPERSIST', 'hfe:ksn', 'FIELDS', 1, 'a')),
            (('JSON.EXPIRE', 'jpe:ksn', 0, 'PATHS', 1, '$.b'), ('HEXPIRE', 'hfe:ksn', 0, 'FIELDS', 1, 'b')),
            (('JSON.EXPIRE', 'jpe:ksn', 2, 'PATHS', 1, '$.a'), ('HEXPIRE', 'hfe:ksn', 2, 'FIELDS', 1, 'a')),
        ]:
            env.assertEqual(primary.execute_command(*json_command), primary.execute_command(*hash_command),
                            message=json_command)

        for name, subscription in subscriptions.items():
            seen = {key: [] for key in keys.values()}
            # Nothing reads the keys, so the last member goes in the background.
            with TimeLimit(30):
                while not all('del' in events for events in seen.values()):
                    message = subscription.get_message(timeout=0.1)
                    if message:
                        seen[message['channel'].split(':', 1)[1]].append(message['data'])
            # A replica replays the expiry as a deletion.
            removal = ('json.expired', 'hexpired') if name == 'primary' else ('json.del', 'hdel')
            env.assertEqual(seen['jpe:ksn'], ['json.set', 'json.expire', 'json.persist', 'json.del', 'json.expire',
                                              removal[0], 'del'], message=name)
            env.assertEqual(seen['hfe:ksn'], ['hset', 'hexpire', 'hpersist', 'hdel', 'hexpire',
                                              removal[1], 'del'], message=name)
    finally:
        for name, conn in servers.items():
            if name in subscriptions:
                subscriptions[name].close()
            conn.config_set('notify-keyspace-events', previous[name])


def test_spec_replica_examples_match_hash():
    env = _env()
    if not env.useSlaves or env.isCluster():
        env.skip()
    primary, replica = env.getConnection(), env.getSlaveConnection()
    primary.execute_command('HSET', 'h', 'x', 1)
    primary.execute_command('JSON.SET', 'j', '$', '{"x":1}')
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)

    env.assertEqual(replica.execute_command('JSON.GET', 'j'), '{"x":1}')
    for command in (('JSON.PEXPIREAT', 'j', 1, 'PATHS', 1, '$.x'), ('HPEXPIREAT', 'h', 1, 'FIELDS', 1, 'x')):
        try:
            reply = replica.execute_command(*command)
        except Exception as error:
            reply = str(error)
        env.assertContains('read only replica', str(reply), message=command)
    env.assertEqual(replica.execute_command('JSON.TTL', 'j', 'PATHS', 1, '$.x'), [-1])

    def expect_hidden_but_stored():
        env.assertEqual(replica.execute_command('JSON.GET', 'j'), '{}')
        env.assertEqual(replica.execute_command('HGETALL', 'h'), {})
        env.assertEqual(replica.execute_command('JSON.OBJLEN', 'j'), 1)
        env.assertEqual(replica.execute_command('HLEN', 'h'), 1)
        env.assertEqual(replica.execute_command('EXISTS', 'j', 'h'), 2)

    try:
        replica.config_set('replica-read-only', 'no')
        # The replica records the past deadline instead of deleting, so the reply is 1 and not 2.
        env.assertEqual(replica.execute_command('HPEXPIREAT', 'h', 1, 'FIELDS', 1, 'x'), [1])
        env.assertEqual(replica.execute_command('JSON.PEXPIREAT', 'j', 1, 'PATHS', 1, '$.x'), [1])
        expect_hidden_but_stored()
    finally:
        replica.config_set('replica-read-only', 'yes')
    expect_hidden_but_stored()
    env.assertEqual(primary.execute_command('JSON.GET', 'j'), '{"x":1}')
    env.assertEqual(primary.execute_command('HGETALL', 'h'), {'x': '1'})


# --- Atomic slot migration ----------------------------------------------------------------------


# Pairs of one document and one hash in the migrated slot. Each group gets this many.
PAIRS = 15
# The source sends each snapshot key this slowly (microseconds), so the migration takes at least 3
# seconds and the commands below reach the destination as a stream.
SNAPSHOT_KEY_DELAY = 20000
# While the import runs, a deadline that must outlast it is moved to between these many ms from now
# whenever less than the first is left. How long the import takes then does not matter.
CROSSING_MS = (3000, 6000)
# Redis checks deadlines against a cached clock, which may lag the real one.
CLOCK_MARGIN = 200


def _now_ms():
    return int(time() * 1000)


def _task_state(connection, task_id):
    for status in connection.execute_command('CLUSTER', 'MIGRATION', 'STATUS', 'ID', task_id):
        return dict(zip(status[0::2], status[1::2])).get('state')
    return None


def _check_due_pair(env, cluster, key, deadline):
    """Before its deadline the member is readable, after it the member is hidden or gone."""
    before = _now_ms()
    seen = {'json': cluster.execute_command('JSON.GET', f'{key}:j', '$.n.x'),
            'hash': cluster.execute_command('HGET', f'{key}:h', 'n.x')}
    after = _now_ms()
    if after < deadline:
        env.assertEqual(seen, {'json': '[1]', 'hash': '1'}, message=f'{key} was lost {deadline - after} ms early')
        return 'early'
    if before > deadline + CLOCK_MARGIN:
        env.assertContains(seen['json'], [None, '[]'], message=f'{key} is {before - deadline} ms late')
        env.assertEqual(seen['hash'], None, message=f'{key} is {before - deadline} ms late')
        return 'late'
    return None


def test_deadlines_survive_atomic_slot_migration_like_hash():
    env = _env(shardsCount=2)
    if env.env != 'oss-cluster':
        env.skip()
    cluster = env.getClusterConnectionIfNeeded()
    destination, source = [shard.getConnection() for shard in env.envRunner.shards]
    # One hash tag puts every key in one slot, which the source must own.
    tag = next(f'jpe{i}' for i in range(1000) if source.execute_command('CLUSTER', 'KEYSLOT', f'jpe{i}') > 8192)
    slot = source.execute_command('CLUSTER', 'KEYSLOT', tag)
    groups = ('future', 'streamed', 'persisted', 'plain', 'due', 'crossing')
    future, streamed, persisted, plain, due, crossing = [
        [f'{{{tag}}}:{group}:{i}' for i in range(PAIRS)] for group in groups]

    def set_deadline(key, deadline, path='$.n.x', field='n.x'):
        env.assertEqual(cluster.execute_command('JSON.PEXPIREAT', f'{key}:j', deadline, 'PATHS', 1, path), [1])
        env.assertEqual(cluster.execute_command('HPEXPIREAT', f'{key}:h', deadline, 'FIELDS', 1, field), [1])

    for key in future + streamed + persisted + plain + due + crossing:
        cluster.execute_command('JSON.SET', f'{key}:j', '$', '{"n":{"x":1},"keep":1}')
        cluster.execute_command('HSET', f'{key}:h', 'n.x', 1, 'keep', 1)
    # The documents behind these hold one member, so its expiry removes the key.
    last_member = f'{{{tag}}}:last-member'
    cluster.execute_command('JSON.SET', f'{last_member}:j', '$', '{"x":1}')
    cluster.execute_command('HSET', f'{last_member}:h', 'x', 1)
    for i, key in enumerate(future):
        set_deadline(key, FUTURE + i)
    for i, key in enumerate(persisted):
        set_deadline(key, FUTURE + i)

    # These fall due while the import runs.
    start = _now_ms()
    deadlines = {key: start + 500 + i * 100 for i, key in enumerate(due)}
    for key, deadline in deadlines.items():
        set_deadline(key, deadline)
    # These are set before the handoff and fall due after it.
    deadlines.update({key: 0 for key in crossing})
    # Set once, so the snapshot carries it. It falls due after the import on all but a slow machine.
    set_deadline(last_member, start + 10000, '$.x', 'x')

    def keep_crossing_deadlines_ahead():
        least, most = CROSSING_MS
        for i, key in enumerate(crossing):
            if deadlines[key] < _now_ms() + least:
                deadlines[key] = _now_ms() + least + (i + 1) * (most - least) // PAIRS
                set_deadline(key, deadlines[key])

    keep_crossing_deadlines_ahead()
    source.config_set('rdb-key-save-delay', SNAPSHOT_KEY_DELAY)
    try:
        task_id = destination.execute_command('CLUSTER', 'MIGRATION', 'IMPORT', slot, slot)
        with TimeLimit(60):
            while _task_state(source, task_id) != 'send-bulk-and-stream':
                sleep(0.01)
        # The snapshot is forked, so these reach the destination as commands.
        for i, key in enumerate(streamed):
            set_deadline(key, FUTURE + i)
        for key in persisted:
            env.assertEqual(cluster.execute_command('JSON.PERSIST', f'{key}:j', 'PATHS', 1, '$.n.x'), [1])
            env.assertEqual(cluster.execute_command('HPERSIST', f'{key}:h', 'FIELDS', 1, 'n.x'), [1])
        env.assertNotEqual(_task_state(destination, task_id), 'completed', message='the import ended too soon')

        # Read the due pairs throughout: under the source, through the handoff, under the destination.
        phases = {'importing': set(), 'completed': set()}
        with TimeLimit(80):
            while not phases['completed'] or _now_ms() < max(deadlines.values()) + CLOCK_MARGIN:
                state = 'completed' if _task_state(destination, task_id) == 'completed' else 'importing'
                if state == 'importing':
                    keep_crossing_deadlines_ahead()
                for key, deadline in deadlines.items():
                    phases[state].add(_check_due_pair(env, cluster, key, deadline))
                sleep(0.05)
    finally:
        source.config_set('rdb-key-save-delay', 0)
    # Members were seen both before and after their deadline, on each side of the handoff.
    for state, seen in phases.items():
        env.assertTrue({'early', 'late'} <= seen, message=f'{state}: {phases}')

    # Nothing reads this pair, so the destination must have scheduled the deadline from the snapshot.
    with TimeLimit(30):
        while destination.execute_command('EXISTS', f'{last_member}:j', f'{last_member}:h'):
            sleep(0.05)

    for keys, member, expected in [
        (future, '1', lambda i: FUTURE + i),
        (streamed, '1', lambda i: FUTURE + i),
        (persisted, '1', lambda i: -1),
        (plain, '1', lambda i: -1),
        (due + crossing, None, lambda i: -2),
    ]:
        for i, key in enumerate(keys):
            document = json.loads(destination.execute_command('JSON.GET', f'{key}:j'))
            env.assertEqual(document, {'n': {'x': 1} if member else {}, 'keep': 1}, message=key)
            env.assertEqual(destination.execute_command('HMGET', f'{key}:h', 'n.x', 'keep'), [member, '1'], message=key)
            env.assertEqual(destination.execute_command('JSON.PEXPIRETIME', f'{key}:j', 'PATHS', 1, '$.n.x'),
                            [expected(i)], message=key)
            env.assertEqual(destination.execute_command('HPEXPIRETIME', f'{key}:h', 'FIELDS', 1, 'n.x'),
                            [expected(i)], message=key)


# --- Nested documents ---------------------------------------------------------------------------


SEED = 21964
ROUNDS = 25
STEPS = 20
# 'a.b' and '0' look like a nested path and an array index, but each names one member.
NAMES = ['a', 'b', 'a.b', '0', 'é']
LEAVES = [1, None, 'text', [], [{'a': 1}]]


class _Model:
    """What a document and its deadlines should be. Paths are tuples of member names."""

    def __init__(self, document):
        self.document, self.deadlines = document, {}
        self.removed = None

    def parent(self, path):
        """The object that holds the last member of `path`, or None."""
        node = self.document
        for name in path[:-1]:
            node = node.get(name) if isinstance(node, dict) else None
        return node if isinstance(node, dict) else None

    def exists(self, path):
        parent = self.parent(path)
        return parent is not None and path[-1] in parent

    def paths(self, node=None, prefix=()):
        node = self.document if node is None else node
        found = []
        for name, value in node.items():
            found.append(prefix + (name,))
            if isinstance(value, dict):
                found += self.paths(value, prefix + (name,))
        return found

    def remove(self, path):
        """Removes a member with its subtree and every deadline in it. An emptied parent stays."""
        if not self.exists(path):
            return False
        self.removed = path, self.parent(path).pop(path[-1])
        self.deadlines = {p: ts for p, ts in self.deadlines.items() if p[:len(path)] != path}
        return True

    def expire(self, path, deadline, condition, past):
        if not self.exists(path):
            return -2
        old = self.deadlines.get(path)
        if not {None: True, 'NX': old is None, 'XX': old is not None,
                'GT': old is not None and deadline > old, 'LT': old is None or deadline < old}[condition]:
            return 0
        if past:
            self.remove(path)
            return 2
        self.deadlines[path] = deadline
        return 1

    def persist(self, path):
        if not self.exists(path):
            return -2
        return 1 if self.deadlines.pop(path, None) is not None else -1

    def deadline(self, path):
        return self.deadlines.get(path, -1) if self.exists(path) else -2


def _json_path(path):
    return '$' + ''.join(f'["{name}"]' for name in path)


def _random_object(rng, depth=3):
    return {name: _random_object(rng, depth - 1) if depth > 1 and rng.random() < 0.6 else rng.choice(LEAVES)
            for name in rng.sample(NAMES, rng.randint(1, 3))}


def _random_path(rng, model):
    """Usually an existing member, sometimes one that is missing."""
    if rng.random() < 0.85:
        return rng.choice(model.paths())
    return tuple(rng.choices(NAMES, k=rng.randint(1, 3)))


def _random_step(rng, env, model):
    """Runs one random command on 'doc' and the model. Returns the command and both replies."""
    action = rng.choices(['expire', 'past', 'due', 'persist', 'del', 'add'], [6, 1, 2, 2, 1, 3])[0]
    paths = [_random_path(rng, model) for _ in range(rng.randint(1, 3))]
    selectors = [_json_path(path) for path in paths]
    if action in ('expire', 'past'):
        past = action == 'past'
        deadline = 1 if past else FUTURE + rng.randint(0, 5)
        condition = rng.choice([None, None, 'NX', 'XX', 'GT', 'LT'])
        command = ('JSON.PEXPIREAT', 'doc', deadline, *([condition] if condition else []),
                   'PATHS', len(paths), *selectors)
        return command, env.cmd(*command), [model.expire(path, deadline, condition, past) for path in paths]
    if action == 'due':
        # Deadlines a few ms apart in random order, so a parent may fall due before or after its
        # child. The script sets them at one instant, so none is due before all are set.
        paths = [path for path in dict.fromkeys(paths) if model.exists(path)]
        if not paths:
            return None, None, None
        command = ('EVAL', """
            local t = redis.call('TIME')
            local now = t[1] * 1000 + math.floor(t[2] / 1000)
            local replies = {}
            for i = 1, #ARGV, 2 do
                replies[#replies + 1] = redis.call('JSON.PEXPIREAT', KEYS[1], now + ARGV[i], 'PATHS', 1, ARGV[i + 1])[1]
            end
            return replies
        """, 1, 'doc', *[arg for path in paths for arg in (rng.randint(5, 20), _json_path(path))])
        reply = env.cmd(*command)
        sleep(0.05)
        for path in paths:
            model.remove(path)
        return command, reply, [1] * len(paths)
    if action == 'persist':
        command = ('JSON.PERSIST', 'doc', 'PATHS', len(paths), *selectors)
        return command, env.cmd(*command), [model.persist(path) for path in paths]
    if action == 'del':
        command = ('JSON.DEL', 'doc', selectors[0])
        return command, env.cmd(*command), int(model.remove(paths[0]))
    # Only adds new members: whether an overwrite clears the deadline is an open question.
    if model.removed and rng.random() < 0.5:
        # The same subtree again, which shows any deadline that outlived it.
        path, value = model.removed
    else:
        holders = [()] + [path for path in model.paths() if isinstance(model.parent(path)[path[-1]], dict)]
        path = rng.choice(holders) + (rng.choice(NAMES),)
        value = _random_object(rng, 2) if rng.random() < 0.5 else rng.choice(LEAVES)
    if model.parent(path) is None or model.exists(path):
        return None, None, None
    model.parent(path)[path[-1]] = json.loads(json.dumps(value))
    command = ('JSON.SET', 'doc', _json_path(path), json.dumps(value))
    return command, env.cmd(*command), 'OK'


def _state(connection, paths):
    document = connection.execute_command('JSON.GET', 'doc')
    deadlines = connection.execute_command('JSON.PEXPIRETIME', 'doc', 'PATHS', len(paths), *map(_json_path, paths))
    return (json.loads(document) if document else None), deadlines


def test_random_nested_deadlines_match_model():
    env = _env()
    primary = env.getClusterConnectionIfNeeded()
    replica = env.getSlaveConnection() if env.useSlaves and not env.isCluster() else None
    rng = random.Random(SEED)

    def check(connection, model, where, history):
        # Every member, and names that never existed or no longer do.
        paths = model.paths() + [(name,) for name in NAMES] + [(a, b) for a in NAMES for b in NAMES]
        expected = (model.document or None), [model.deadline(path) for path in paths]
        actual = _state(connection, paths)
        env.assertEqual(actual, expected, message=f'{where}, seed {SEED}: {history}')
        return actual == expected

    for _ in range(ROUNDS):
        model = _Model(_random_object(rng))
        initial = json.dumps(model.document)
        env.cmd('DEL', 'doc')
        env.expect('JSON.SET', 'doc', '$', initial).ok()
        history = [initial]
        for _ in range(STEPS):
            command, reply, expected = _random_step(rng, env, model)
            if command is None:
                continue
            history.append(command)
            env.assertEqual(reply, expected, message=f'seed {SEED}: {history}')
            # Later steps would only repeat the first mismatch.
            if reply != expected or not check(primary, model, 'primary', history):
                return
            if not model.document:
                break
        if replica:
            env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
            if not check(replica, model, 'replica', history):
                return
        if env.useAof and not env.isCluster():
            env.expect('DEBUG', 'LOADAOF').ok()
            if not check(primary, model, 'AOF reload', history):
                return


# --- Members that are due but not removed yet ---------------------------------------------------


# Every member of this document falls due except `keep`.
DUE_MEMBERS = {'s': 'text', 'a': [1, 2], 'num': 5, 'b': True, 'o': {'x': 1}}
READS = [
    ('JSON.GET', '$'), ('JSON.GET', '.'), ('JSON.GET', '$.s', '$.keep'), ('JSON.GET', '$.*'), ('JSON.GET', '$..x'),
    ('JSON.GET', '.s'), ('JSON.TYPE', '$.s'), ('JSON.TYPE', '.s'), ('JSON.TYPE', '$.*'),
    ('JSON.STRLEN', '$.s'), ('JSON.STRLEN', '.s'), ('JSON.ARRLEN', '$.a'), ('JSON.ARRLEN', '.a'),
    ('JSON.ARRINDEX', '$.a', '2'), ('JSON.ARRINDEX', '.a', '2'), ('JSON.OBJKEYS', '$'), ('JSON.OBJKEYS', '$.o'),
    ('JSON.OBJLEN', '$.o'), ('JSON.RESP', '$'), ('JSON.RESP', '.s'), ('JSON.COUNT', '$.*'), ('JSON.PATH', '$.*'),
]
WRITES = [
    ('JSON.SET', '$.num', '7', 'XX'), ('JSON.SET', '$.num', '7', 'NX'), ('JSON.SET', '$.o.x', '7'),
    ('JSON.NUMINCRBY', '$.num', '1'), ('JSON.NUMINCRBY', '.num', '1'), ('JSON.NUMMULTBY', '$.num', '2'),
    ('JSON.NUMPOWBY', '$.num', '2'), ('JSON.STRAPPEND', '$.s', '"!"'), ('JSON.STRAPPEND', '.s', '"!"'),
    ('JSON.TOGGLE', '$.b'), ('JSON.TOGGLE', '.b'), ('JSON.ARRAPPEND', '$.a', '3'), ('JSON.ARRINSERT', '$.a', 0, '3'),
    ('JSON.ARRPOP', '$.a'), ('JSON.ARRTRIM', '$.a', 0, 0), ('JSON.CLEAR', '$.o'), ('JSON.CLEAR', '$.*'),
    ('JSON.MERGE', '$.o', '{"y":2}'), ('JSON.MERGE', '$', '{"o":{"y":2}}'), ('JSON.DEL', '$.o'), ('JSON.FORGET', '$.*'),
]


def _reply(connection, key, command):
    try:
        reply = connection.execute_command(command[0], key, *command[1:])
    except ResponseError as error:
        return f'error: {error}'.replace(key, 'KEY')
    # A JSON.GET of several paths returns them in no fixed order.
    return json.loads(reply) if command[0] == 'JSON.GET' and reply else reply


def _prepare_due_and_twin(env, connection, commands):
    """One document per command whose members are due, and a twin that never had those members."""
    names = [f'"{name}"' for name in DUE_MEMBERS]
    for i in range(len(commands)):
        connection.execute_command('JSON.SET', f'twin:{i}', '$', '{"keep":1}')
        connection.execute_command('JSON.SET', f'due:{i}', '$', json.dumps({**DUE_MEMBERS, 'keep': 1}))
        reply = connection.execute_command('JSON.PEXPIRE', f'due:{i}', 20, 'PATHS', len(names),
                                           *[f'$[{name}]' for name in names])
        env.assertEqual(reply, [1] * len(names))
    sleep(0.1)


def test_single_key_commands_treat_due_members_as_missing():
    env = _env(moduleArgs=LAZY_ONLY)
    connection = env.getClusterConnectionIfNeeded()
    commands = READS + WRITES
    _prepare_due_and_twin(env, connection, commands)
    for i, command in enumerate(commands):
        env.assertEqual(_reply(connection, f'due:{i}', command), _reply(connection, f'twin:{i}', command),
                        message=command)
        env.assertEqual(connection.execute_command('JSON.GET', f'due:{i}'),
                        connection.execute_command('JSON.GET', f'twin:{i}'), message=f'after {command}')


def test_replica_reads_treat_due_members_as_missing():
    env = _env(moduleArgs=LAZY_ONLY)
    if not env.useSlaves or env.isCluster():
        env.skip()
    replica = env.getSlaveConnection()
    # The length counts hidden members, like HLEN.
    reads = [command for command in READS if command[0] != 'JSON.OBJLEN']
    _prepare_due_and_twin(env, env.getConnection(), reads)
    env.expect('WAIT', 1, 30000).equal(1)
    for i, command in enumerate(reads):
        # All members are still stored, so the replica hides them by itself.
        env.assertEqual(replica.execute_command('JSON.OBJLEN', f'due:{i}', '.'), len(DUE_MEMBERS) + 1)
        env.assertEqual(_reply(replica, f'due:{i}', command), _reply(replica, f'twin:{i}', command), message=command)


# --- Transactions, functions, client-side caching and key TTL -----------------------------------


def _set_pair(connection, ttl=None):
    """The same two members in a document and in a hash. `ttl` is for the member `a`, in ms."""
    connection.delete('{p}j', '{p}h')
    connection.execute_command('JSON.SET', '{p}j', '$', '{"a":1,"keep":1}')
    connection.execute_command('HSET', '{p}h', 'a', 1, 'keep', 1)
    if ttl is not None:
        connection.execute_command('JSON.PEXPIRE', '{p}j', ttl, 'PATHS', 1, '$.a')
        connection.execute_command('HPEXPIRE', '{p}h', ttl, 'FIELDS', 1, 'a')


def _wait_until_removed(connection):
    """Waits for the background removal of `a`, with commands that do not remove it themselves."""
    def stored_sizes():
        return [connection.debug_object(key)['serializedlength'] for key in ('{p}j', '{p}h')]

    before = stored_sizes()
    with TimeLimit(30):
        while any(now == then for now, then in zip(stored_sizes(), before)):
            sleep(0.01)


def test_watch_sees_member_expiry_like_hash():
    env = _env()
    if env.isCluster():
        env.skip()
    connection = env.getConnection()
    changes = {
        'background expiry': (1000, lambda: _wait_until_removed(connection)),
        'new deadline': (None, lambda: (connection.execute_command('JSON.EXPIRE', '{p}j', 100, 'PATHS', 1, '$.a'),
                                        connection.execute_command('HEXPIRE', '{p}h', 100, 'FIELDS', 1, 'a'))),
        'persist': (FUTURE // 1000, lambda: (connection.execute_command('JSON.PERSIST', '{p}j', 'PATHS', 1, '$.a'),
                                             connection.execute_command('HPERSIST', '{p}h', 'FIELDS', 1, 'a'))),
        'nothing': (None, lambda: None),
    }
    for name, (ttl, change) in changes.items():
        _set_pair(connection, ttl)
        replies = {}
        with connection.client() as on_json, connection.client() as on_hash:
            for key, client in (('{p}j', on_json), ('{p}h', on_hash)):
                client.execute_command('WATCH', key)
            change()
            for key, client in (('{p}j', on_json), ('{p}h', on_hash)):
                client.execute_command('MULTI')
                client.execute_command('ECHO', 'ran')
                replies[key] = client.execute_command('EXEC')
        env.assertEqual(replies['{p}j'], replies['{p}h'], message=name)
        env.assertEqual(replies['{p}j'], ['ran'] if name == 'nothing' else None, message=name)


def test_transaction_keeps_one_view_of_a_member_like_hash():
    env = _env(moduleArgs=LAZY_ONLY)
    if env.isCluster():
        env.skip()
    connection = env.getConnection()

    def read_twice(pause):
        with connection.client() as client:
            client.execute_command('MULTI')
            for step in range(2):
                client.execute_command('JSON.GET', '{p}j', '$.a')
                client.execute_command('HGET', '{p}h', 'a')
                if step == 0:
                    client.execute_command('DEBUG', 'SLEEP', pause)
            first_json, first_hash, _, second_json, second_hash = client.execute_command('EXEC')
        return (first_json, second_json), (first_hash, second_hash)

    # The deadline passes between the two reads. Both see the time at which EXEC started.
    _set_pair(connection, 1000)
    env.assertEqual(read_twice(1.2), (('[1]', '[1]'), ('1', '1')))
    env.assertEqual(read_twice(0), (('[]', '[]'), (None, None)))


def test_functions_hide_due_members_like_hash():
    env = _env(moduleArgs=LAZY_ONLY)
    if env.isCluster():
        env.skip()
    connection = env.getConnection()
    connection.execute_command('FUNCTION', 'LOAD', 'REPLACE', """#!lua name=jpe
        local function read(keys)
            return {redis.call('JSON.GET', keys[1], '$.a'), redis.call('HGET', keys[2], 'a'),
                    redis.call('JSON.TTL', keys[1], 'PATHS', 1, '$.a')[1],
                    redis.call('HTTL', keys[2], 'FIELDS', 1, 'a')[1]}
        end
        redis.register_function{function_name='jpe_read', callback=read, flags={'no-writes'}}
    """)
    for call in ('FCALL', 'FCALL_RO'):
        _set_pair(connection)
        env.assertEqual(connection.execute_command(call, 'jpe_read', 2, '{p}j', '{p}h'), ['[1]', '1', -1, -1],
                        message=call)
        _set_pair(connection, 20)
        sleep(0.1)
        env.assertEqual(connection.execute_command(call, 'jpe_read', 2, '{p}j', '{p}h'), ['[]', None, -2, -2],
                        message=call)


def test_client_tracking_reports_member_expiry_like_hash():
    env = _env()
    if env.isCluster():
        env.skip()
    connection = env.getConnection()
    _set_pair(connection, 1000)
    invalidations = connection.pubsub(ignore_subscribe_messages=True)
    invalidations.subscribe('__redis__:invalidate')
    invalidations.get_message(timeout=1)
    listener, = connection.client_list(_type='pubsub')
    with connection.client() as reader:
        reader.execute_command('CLIENT', 'TRACKING', 'ON', 'REDIRECT', listener['id'])
        # Only the member that stays is read: the client caches the key.
        env.assertEqual(reader.execute_command('JSON.GET', '{p}j', '$.keep'), '[1]')
        env.assertEqual(reader.execute_command('HGET', '{p}h', 'keep'), '1')
        reported = []
        with TimeLimit(30):
            while len(reported) < 2:
                message = invalidations.get_message(timeout=0.1)
                if message:
                    reported += message['data']
        env.assertEqual(sorted(reported), ['{p}h', '{p}j'])
        reader.execute_command('CLIENT', 'TRACKING', 'OFF')
    invalidations.close()


def test_key_ttl_and_member_ttl_are_independent_like_hash():
    env = _env()
    connection = env.getClusterConnectionIfNeeded()

    def both(command, *args):
        return [connection.execute_command(command, key, *args) for key in ('{p}j', '{p}h')]

    def member_ttls():
        return [connection.execute_command('JSON.PEXPIRETIME', '{p}j', 'PATHS', 1, '$.a'),
                connection.execute_command('HPEXPIRETIME', '{p}h', 'FIELDS', 1, 'a')]

    # The member expires first. The key keeps its TTL.
    _set_pair(connection, 50)
    both('PEXPIREAT', FUTURE)
    sleep(0.1)
    env.assertEqual(connection.execute_command('JSON.GET', '{p}j'), '{"keep":1}')
    env.assertEqual(connection.execute_command('HGETALL', '{p}h'), {'keep': '1'})
    env.assertEqual(both('PEXPIRETIME'), [FUTURE, FUTURE])

    # Cancelling one leaves the other.
    _set_pair(connection)
    connection.execute_command('JSON.PEXPIREAT', '{p}j', FUTURE + 1, 'PATHS', 1, '$.a')
    connection.execute_command('HPEXPIREAT', '{p}h', FUTURE + 1, 'FIELDS', 1, 'a')
    both('PEXPIREAT', FUTURE)
    env.assertEqual(member_ttls(), [[FUTURE + 1], [FUTURE + 1]])
    env.assertEqual([int(reply) for reply in both('PERSIST')], [1, 1])
    env.assertEqual(member_ttls(), [[FUTURE + 1], [FUTURE + 1]])
    both('PEXPIREAT', FUTURE)
    connection.execute_command('JSON.PERSIST', '{p}j', 'PATHS', 1, '$.a')
    connection.execute_command('HPERSIST', '{p}h', 'FIELDS', 1, 'a')
    env.assertEqual(both('PEXPIRETIME'), [FUTURE, FUTURE])

    # The key expires first. A new key with the same name starts without member deadlines.
    connection.execute_command('JSON.PEXPIREAT', '{p}j', FUTURE + 1, 'PATHS', 1, '$.a')
    connection.execute_command('HPEXPIREAT', '{p}h', FUTURE + 1, 'FIELDS', 1, 'a')
    both('PEXPIRE', 20)
    sleep(0.1)
    env.assertEqual([connection.exists(key) for key in ('{p}j', '{p}h')], [0, 0])
    connection.execute_command('JSON.SET', '{p}j', '$', '{"a":1,"keep":1}')
    connection.execute_command('HSET', '{p}h', 'a', 1, 'keep', 1)
    env.assertEqual(member_ttls(), [[-1], [-1]])


# --- JSON.MGET and JSON.MSET on members that are due but not removed yet -------------------------


def _prepare_documents(connection, prefix, due):
    """Three documents in one slot. If `due`, some members have expired. If not, they never existed."""
    connection.execute_command('JSON.SET', f'{prefix}:live', '$', '{"s":"live","keep":1}')
    some = {**DUE_MEMBERS, 'keep': 1} if due else {'keep': 1}
    connection.execute_command('JSON.SET', f'{prefix}:some', '$', json.dumps(some))
    if due:
        connection.execute_command('JSON.SET', f'{prefix}:all', '$', json.dumps(DUE_MEMBERS))
        for name in ('some', 'all'):
            connection.execute_command('JSON.PEXPIRE', f'{prefix}:{name}', 20, 'PATHS', len(DUE_MEMBERS),
                                       *[f'$.{member}' for member in DUE_MEMBERS])


def _wait_for_first_sync(env):
    """After it, the replica runs each command itself instead of loading the result as a snapshot."""
    if env.useSlaves and not env.isCluster():
        env.expect('SET', 'synced', 1).equal(True)
        env.expect('WAIT', 1, 30000).equal(1)


def _multi_key_reply(connection, *command):
    try:
        return connection.execute_command(*command)
    except ResponseError as error:
        return f'error: {error}'


def _documents(connection, prefix):
    """What each document holds, and the deadlines of the members that fell due."""
    keys = [f'{prefix}:{name}' for name in ('live', 'some', 'all')]
    return [(connection.execute_command('JSON.GET', key),
             connection.execute_command('JSON.PEXPIRETIME', key, 'PATHS', len(DUE_MEMBERS),
                                        *[f'$.{member}' for member in DUE_MEMBERS])) for key in keys]


def test_mget_treats_due_members_as_missing():
    env = _env(moduleArgs=LAZY_ONLY)
    connection = env.getClusterConnectionIfNeeded()
    _set_pair(connection, 20)
    paths = ['$', '.', '$.s', '.s', '$.*', '$..x', '$.keep']
    for i in range(len(paths)):
        _prepare_documents(connection, f'{{due{i}}}', due=True)
        _prepare_documents(connection, f'{{twin{i}}}', due=False)
    sleep(0.1)
    env.assertEqual(connection.execute_command('HMGET', '{p}h', 'a', 'keep'), [None, '1'])
    env.assertEqual(connection.execute_command('JSON.MGET', '{p}j', '$.a'), ['[]'])
    for i, path in enumerate(paths):
        # Every key counts, not only the first, and a key may repeat.
        due, twin = [_multi_key_reply(connection, 'JSON.MGET', *[f'{{{kind}{i}}}:{name}' for name in
                                      ('live', 'some', 'all', 'missing', 'some')], path) for kind in ('due', 'twin')]
        env.assertEqual(due, twin, message=path)
        env.assertEqual(_documents(connection, f'{{due{i}}}'), _documents(connection, f'{{twin{i}}}'), message=path)


def test_mset_on_due_members_keeps_the_new_values():
    env = _env(moduleArgs=LAZY_ONLY)
    connection = env.getClusterConnectionIfNeeded()
    _wait_for_first_sync(env)
    _set_pair(connection, 20)
    writes = [
        [('some', '$.s', '"new"')],
        [('some', '$', '{"s":"new"}')],
        [('all', '$', '{"s":"new"}')],
        # The due member is not in the first key.
        [('live', '$.keep', '2'), ('some', '$.num', '7'), ('all', '$', '{"o":{"x":7}}')],
        [('some', '$.num', '7'), ('some', '$.s', '"new"')],
        # What the path needs has expired: the parent, and then the key, which fails the whole command.
        [('some', '$.o.x', '7')],
        [('live', '$.keep', '2'), ('all', '$.s', '"new"')],
    ]
    for i in range(len(writes)):
        _prepare_documents(connection, f'{{due{i}}}', due=True)
        _prepare_documents(connection, f'{{twin{i}}}', due=False)
    sleep(0.1)
    connection.execute_command('HSET', '{p}h', 'a', 2)
    env.assertEqual(connection.execute_command('JSON.MSET', '{p}j', '$.a', 2), 'OK')
    env.assertEqual(connection.execute_command('HGETALL', '{p}h'), {'a': '2', 'keep': '1'})
    env.assertEqual(json.loads(connection.execute_command('JSON.GET', '{p}j')), {'a': 2, 'keep': 1})
    env.assertEqual(connection.execute_command('HPEXPIRETIME', '{p}h', 'FIELDS', 1, 'a'), [-1])
    env.assertEqual(connection.execute_command('JSON.PEXPIRETIME', '{p}j', 'PATHS', 1, '$.a'), [-1])

    def check(where, connection):
        for i, write in enumerate(writes):
            env.assertEqual(_documents(connection, f'{{due{i}}}'), _documents(connection, f'{{twin{i}}}'),
                            message=f'{where}: {write}')

    for i, write in enumerate(writes):
        due, twin = [_multi_key_reply(connection, 'JSON.MSET', *[arg for name, path, value in write for arg in
                                      (f'{{{kind}{i}}}:{name}', path, value)]) for kind in ('due', 'twin')]
        env.assertEqual(due, twin, message=write)
    check('primary', connection)
    if env.isCluster():
        return
    # The old members must be deleted before the write there too.
    if env.useSlaves:
        env.expect('WAIT', 1, 30000).equal(1)
        check('replica', env.getSlaveConnection())
    if env.useAof:
        env.expect('DEBUG', 'LOADAOF').ok()
        check('AOF reload', connection)


# --- The C API that other modules use to read documents ------------------------------------------


# REDISMODULE_OPEN_KEY_ACCESS_EXPIRED, with which RedisModule_HashGet returns expired fields too.
ACCESS_EXPIRED = 1 << 21
# Each command opens the key in another way and returns how many values it finds.
C_API_READS = ['LLAPI.ITER_LEN', 'LLAPI.OPENFROMSTR', 'LLAPI.OPENFLAGS', 'LLAPI.GETJSONFROMHANDLE']


def test_c_api_hides_due_members_like_hash():
    env = _env_with_c_api()
    env.skipOnVersionSmaller('8.6')
    if env.isCluster():
        env.skip()
    primary = env.getConnection()
    servers = {'primary': primary}
    if env.useSlaves:
        servers['replica'] = env.getSlaveConnection()
    _wait_for_first_sync(env)
    for connection in servers.values():
        connection.config_set(TIME_PERCENT, 0)
    stored = {'a': 1, 'n': {'x': 2}, 'm': {'y': 3, 'z': 4}, 'keep': 5}
    visible = {'m': {'z': 4}, 'keep': 5}
    # Each read gets its own document, because reading may also remove the due members.
    reads = [('LLAPI.GETJSON', '$'), *[(command, '$..*') for command in C_API_READS],
             ('LLAPI.OPENFLAGS', '$..*', ACCESS_EXPIRED)]
    for name in servers:
        for i in range(len(reads)):
            for kind, deadline in (('due', _now_ms() + 500), ('live', FUTURE)):
                key = f'{name}:{kind}:{i}'
                primary.execute_command('JSON.SET', key, '$', json.dumps(stored))
                reply = primary.execute_command('JSON.PEXPIREAT', key, deadline, 'PATHS', 3, '$.a', '$.n', '$.m.y')
                env.assertEqual(reply, [1, 1, 1], message=key)
    sleep(0.6)
    if env.useSlaves:
        env.expect('WAIT', 1, 30000).equal(1)
    for name, connection in servers.items():
        for i, (command, *arguments) in enumerate(reads):
            replies = {kind: connection.execute_command(command, f'{name}:{kind}:{i}', *arguments)
                       for kind in ('live', 'due')}
            if command == 'LLAPI.GETJSON':
                replies = {kind: json.loads(reply) for kind, reply in replies.items()}
                expected = {'live': stored, 'due': visible}
            else:
                # The four top members and the three nested ones, of which four are due.
                expected = {'live': 7, 'due': 7 if ACCESS_EXPIRED in arguments else 3}
            env.assertEqual(replies, expected, message=f'{name}: {command} {arguments}')


# --- Members that are removed and created again -------------------------------------------------


# The member with a deadline, the command that removes it, and the command that creates it again.
# JSON.DEL is covered by the nested documents above.
RECREATED = [
    ('$.a', ('JSON.MERGE', '$', '{"a":null}'), ('JSON.SET', '$.a', '2')),
    ('$.a', ('JSON.MERGE', '$', '{"a":null}'), ('JSON.MERGE', '$', '{"a":2}')),
    ('$.o.x', ('JSON.MERGE', '$.o', '{"x":null}'), ('JSON.SET', '$.o.x', '2')),
    ('$.o.x', ('JSON.MERGE', '$', '{"o":null}'), ('JSON.SET', '$.o', '{"x":2}')),
    ('$.a', ('JSON.CLEAR', '$'), ('JSON.SET', '$.a', '2')),
    ('$.o.x', ('JSON.CLEAR', '$.o'), ('JSON.SET', '$.o.x', '2')),
    ('$.o.x', ('JSON.CLEAR', '$.*'), ('JSON.SET', '$.o.x', '2')),
]


def test_recreated_members_start_without_a_deadline_like_hash():
    env = _env()
    connection = env.getClusterConnectionIfNeeded()
    _wait_for_first_sync(env)
    connection.execute_command('HSET', 'h', 'a', 1, 'keep', 'text')
    connection.execute_command('HPEXPIREAT', 'h', FUTURE, 'FIELDS', 2, 'a', 'keep')
    connection.execute_command('HDEL', 'h', 'a')
    connection.execute_command('HSET', 'h', 'a', 2)
    env.assertEqual(connection.execute_command('HPEXPIRETIME', 'h', 'FIELDS', 2, 'a', 'keep'), [-1, FUTURE])

    def check(where, connection):
        for i, (path, remove, create) in enumerate(RECREATED):
            # A member that stayed keeps its deadline. JSON.CLEAR leaves the text alone unless it clears the root.
            kept = -2 if remove == ('JSON.CLEAR', '$') else FUTURE
            env.assertEqual(connection.execute_command('JSON.GET', f'doc:{i}', path), '[2]')
            env.assertEqual(connection.execute_command('JSON.PEXPIRETIME', f'doc:{i}', 'PATHS', 2, path, '$.keep'),
                            [-1, kept], message=f'{where}: {remove}, {create}')

    for i, (path, remove, create) in enumerate(RECREATED):
        connection.execute_command('JSON.SET', f'doc:{i}', '$', '{"a":1,"o":{"x":1},"keep":"text"}')
        reply = connection.execute_command('JSON.PEXPIREAT', f'doc:{i}', FUTURE, 'PATHS', 2, path, '$.keep')
        env.assertEqual(reply, [1, 1])
        for command in (remove, create):
            connection.execute_command(command[0], f'doc:{i}', *command[1:])
    check('primary', connection)
    if env.isCluster():
        return
    if env.useSlaves:
        env.expect('WAIT', 1, 30000).equal(1)
        check('replica', env.getSlaveConnection())
    if env.useAof:
        env.expect('DEBUG', 'LOADAOF').ok()
        check('AOF reload', connection)


# --- Unusual member names -----------------------------------------------------------------------


# A replica receives an expiry as JSON.DEL with the member's path, so each name must survive quoting.
UNUSUAL_NAMES = ['', ' ', '$', '*', '.', '..a', '0', '-1', "'", '"', '\\', "\\'", '\\\\', "a']['b", 'a"]["b',
                 '[?(@.a)]', 'line\nbreak', 'tab\t', '\x01', 'é', 'e\u0301', '😀', '\\u0041', 'x' * 5000]


def _quoted_path(path):
    return '$' + ''.join('["%s"]' % name.replace('\\', '\\\\').replace('"', '\\"') for name in path)


def test_expiry_of_unusual_names_deletes_only_that_member():
    env = _env()
    primary = env.getClusterConnectionIfNeeded()
    replica = env.getSlaveConnection() if env.useSlaves and not env.isCluster() else None
    # One document holds every name, so deleting the wrong member shows. The nested copies check
    # that every segment is quoted, not only the last.
    holders = [('n',), ("it's", '"quoted"', '\\')]
    document = {'n': dict.fromkeys(UNUSUAL_NAMES, 1), "it's": {'"quoted"': {'\\': dict.fromkeys(UNUSUAL_NAMES, 1)}}}
    env.expect('JSON.SET', 'doc', '$', json.dumps(document)).ok()
    for i, name in enumerate(UNUSUAL_NAMES):
        for holder in holders:
            path = _quoted_path(holder + (name,))
            # Both ways to delete: at once for a deadline in the past, otherwise when it expires.
            past = i % 2
            command = 'JSON.PEXPIREAT' if past else 'JSON.PEXPIRE'
            env.expect(command, 'doc', 1, 'PATHS', 1, path).equal([2 if past else 1])
            node = document
            for segment in holder:
                node = node[segment]
            del node[name]
        sleep(0.01)
        env.assertEqual(json.loads(primary.execute_command('JSON.GET', 'doc')), document, message=repr(name[:20]))
        if replica:
            env.assertEqual(primary.execute_command('WAIT', 1, 30000), 1)
            env.assertEqual(json.loads(replica.execute_command('JSON.GET', 'doc')), document, message=repr(name[:20]))
            # The length counts what is stored, so the member is deleted there and not only hidden.
            for holder in holders:
                env.assertEqual(replica.execute_command('JSON.OBJLEN', 'doc', _quoted_path(holder)),
                                [len(UNUSUAL_NAMES) - i - 1], message=repr(name[:20]))
    if env.useAof and not env.isCluster():
        env.expect('DEBUG', 'LOADAOF').ok()
        env.assertEqual(json.loads(primary.execute_command('JSON.GET', 'doc')), document)


# --- Failover -----------------------------------------------------------------------------------


FAILOVER_PAIRS = 200


def _wait_for_failover(connection):
    with TimeLimit(30):
        while connection.info('replication')['master_failover_state'] != 'no-failover':
            sleep(0.01)


def _wait_for_link(replica):
    with TimeLimit(30):
        while replica.info('replication').get('master_link_status') != 'up':
            sleep(0.01)


def test_members_falling_due_during_failover_expire_like_hash():
    env = _env()
    if not env.useSlaves or env.isCluster():
        env.skip()
    old, new = env.getConnection(), env.getSlaveConnection()
    env.expect('SET', 'synced', 1).equal(True)
    env.expect('WAIT', 1, 30000).equal(1)
    # A third falls due before, during and after the failover, a third keeps its deadline, and the
    # last third holds one member, so its expiry removes the key.
    start = _now_ms()
    with old.pipeline(transaction=False) as pipe:
        for i in range(FAILOVER_PAIRS):
            single = i % 3 == 2
            deadline = FUTURE + i if i % 3 == 1 else start + 500 + i * 20
            pipe.execute_command('JSON.SET', f'j:{i}', '$', '{"n":1}' if single else '{"n":1,"keep":1}')
            pipe.execute_command('HSET', f'h:{i}', 'n', 1, *([] if single else ['keep', 1]))
            pipe.execute_command('JSON.PEXPIREAT', f'j:{i}', deadline, 'PATHS', 1, '$.n')
            pipe.execute_command('HPEXPIREAT', f'h:{i}', deadline, 'FIELDS', 1, 'n')
        pipe.execute()
    last_deadline = start + 500 + FAILOVER_PAIRS * 20
    sleep(max(0, start + 1000 - _now_ms()) / 1000)
    try:
        old.execute_command('FAILOVER')
        _wait_for_failover(old)
        _wait_for_link(old)
        env.assertEqual(new.info('replication')['role'], 'master')
        env.assertLess(_now_ms(), last_deadline, message='the failover took too long for any member to outlast it')

        # Nothing reads the members, so the new primary must have scheduled the deadlines it received as a replica.
        singles = [f'{kind}:{i}' for i in range(2, FAILOVER_PAIRS, 3) for kind in 'jh']
        with TimeLimit(60):
            while new.exists(*singles):
                sleep(0.05)
        env.assertEqual(new.execute_command('WAIT', 1, 30000), 1)
        for name, connection in (('new primary', new), ('old primary', old)):
            for i in range(FAILOVER_PAIRS):
                document = connection.execute_command('JSON.GET', f'j:{i}')
                fields = connection.execute_command('HGETALL', f'h:{i}')
                expected = [{'keep': 1}, {'n': 1, 'keep': 1}, None][i % 3]
                env.assertEqual(json.loads(document) if document else None, expected, message=f'{name} j:{i}')
                env.assertEqual({field: int(value) for field, value in fields.items()}, expected or {},
                                message=f'{name} h:{i}')
                env.assertEqual(connection.execute_command('JSON.PEXPIRETIME', f'j:{i}', 'PATHS', 1, '$.n'),
                                connection.execute_command('HPEXPIRETIME', f'h:{i}', 'FIELDS', 1, 'n') or [-2],
                                message=f'{name} {i}')
                if expected:
                    # On the old primary, now a replica, the length counts what is stored.
                    env.assertEqual(connection.execute_command('JSON.OBJLEN', f'j:{i}', '.'), len(expected),
                                    message=f'{name} j:{i}')
    finally:
        if new.info('replication')['role'] == 'master':
            _wait_for_link(old)
            new.execute_command('FAILOVER')
            _wait_for_failover(new)
            _wait_for_link(new)


# --- Setting and older Redis --------------------------------------------------------------------


def test_active_expire_time_percent_accepts_only_0_to_25():
    env = _env()
    env.expect('CONFIG', 'GET', TIME_PERCENT).equal([TIME_PERCENT, '5'])
    try:
        for value in ('0', '25', '7'):
            env.expect('CONFIG', 'SET', TIME_PERCENT, value).ok()
            env.expect('CONFIG', 'GET', TIME_PERCENT).equal([TIME_PERCENT, value])
        for value in ('-1', '26', '2.5', 'abc', ''):
            env.expect('CONFIG', 'SET', TIME_PERCENT, value).raiseError().contains(TIME_PERCENT)
            env.expect('CONFIG', 'GET', TIME_PERCENT).equal([TIME_PERCENT, '7'])
    finally:
        env.cmd('CONFIG', 'SET', TIME_PERCENT, 5)


def test_active_expire_time_percent_0_stops_only_background_removal():
    env = _env()
    if env.isCluster():
        env.skip()
    env.expect('CONFIG', 'SET', TIME_PERCENT, 0).ok()
    try:
        # The only member expires, so its removal deletes the key. EXISTS shows that without removing it.
        for key in ('read', 'unread'):
            env.expect('JSON.SET', key, '$', '{"a":1}').ok()
            env.expect('JSON.PEXPIRE', key, 20, 'PATHS', 1, '$.a').equal([1])
        sleep(1)  # about ten background cycles
        env.expect('EXISTS', 'read', 'unread').equal(2)
        env.expect('JSON.GET', 'read').equal(None)
        env.expect('EXISTS', 'read', 'unread').equal(1)
        env.expect('CONFIG', 'SET', TIME_PERCENT, 25).ok()
        with TimeLimit(30):
            while env.cmd('EXISTS', 'unread'):
                sleep(0.01)
    finally:
        env.cmd('CONFIG', 'SET', TIME_PERCENT, 5)


def test_older_redis_rejects_path_expiration_and_keeps_the_document():
    env = Env(decodeResponses=True)
    if server_version_is_at_least('8.6'):
        env.skip()
    connection = env.getClusterConnectionIfNeeded()
    connection.execute_command('JSON.SET', 'doc', '$', '{"a":1}')
    commands = [(f'JSON.{name}',) for name in ('TTL', 'PTTL', 'EXPIRETIME', 'PEXPIRETIME', 'PERSIST')]
    # Where the feature is supported, a time in the past deletes the member at once.
    commands += [('JSON.EXPIRE', 0), ('JSON.PEXPIRE', 0), ('JSON.EXPIREAT', 1), ('JSON.PEXPIREAT', 1)]
    commands += [('JSON.EXPIRE', 100), ('JSON.PEXPIRE', 100)]
    commands += [('JSON.EXPIREAT', FUTURE // 1000), ('JSON.PEXPIREAT', FUTURE)]
    for name, *time_argument in commands:
        for key in ('doc', 'missing'):
            error = _reply(connection, key, (name, *time_argument, 'PATHS', 1, '$.a'))
            env.assertEqual(error, 'error: path expiration requires Redis key metadata support', message=(name, key))
    env.assertEqual(connection.execute_command('JSON.GET', 'doc'), '{"a":1}')
