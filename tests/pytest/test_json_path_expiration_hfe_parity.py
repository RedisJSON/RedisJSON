"""JSON path expiration compared with hash field expiration, beyond single commands (MOD-21964).

The feature aims to behave like hash field expiration, so wherever a hash equivalent exists these
tests run it next to the JSON command and expect the same result. They cover the examples in the
feature spec, atomic slot migration, and nested documents, which hashes do not have and which are
checked against a small model instead.
"""

import json
import random
from time import sleep, time

from RLTest import Env

from common import TimeLimit


FUTURE = 4102444800000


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
