import contextlib
from time import monotonic, sleep

from RLTest import Env

FUTURE = 4102444800000
TIME_PERCENT = 'json-active-expire-time-percent'
HASH_TO_JSON = {'hexpire': 'json.expire', 'hpersist': 'json.persist', 'hexpired': 'json.expired',
                'hdel': 'json.del', 'del': 'del'}


def _env():
    env = Env(decodeResponses=True, moduleArgs=f'{TIME_PERCENT} 0')
    env.skipOnVersionSmaller('8.6')
    if env.isCluster():
        env.skip()
    return env


@contextlib.contextmanager
def _events(conn, db=0):
    previous = conn.config_get('notify-keyspace-events')['notify-keyspace-events']
    conn.config_set('notify-keyspace-events', 'KA')
    conn.execute_command('DEBUG', 'SET-ACTIVE-EXPIRE', 0)
    pubsub = conn.pubsub()
    pubsub.psubscribe(f'__keyspace@{db}__:*')
    while pubsub.get_message(timeout=1) is None:
        pass

    def drain():
        seen = {}
        while (msg := pubsub.get_message(timeout=0.2)) is not None:
            if msg['type'] == 'pmessage':
                seen.setdefault(msg['channel'].split('__:', 1)[1], []).append(msg['data'])
        return seen

    try:
        yield drain
    finally:
        pubsub.close()
        conn.execute_command('DEBUG', 'SET-ACTIVE-EXPIRE', 1)
        conn.config_set('notify-keyspace-events', previous)


def _both(conn, members, expired='', ttl=''):
    conn.delete('doc', 'hash')
    conn.execute_command('JSON.SET', 'doc', '$', '{%s}' % ','.join(f'"{m}":1' for m in members))
    conn.hset('hash', mapping={m: 1 for m in members})
    for names, suffix, when in ((ttl, 'AT', FUTURE), (expired, '', 25)):
        if names:
            conn.execute_command(f'JSON.PEXPIRE{suffix}', 'doc', when, 'PATHS', len(names), *[f'$.{n}' for n in names])
            conn.execute_command(f'HPEXPIRE{suffix}', 'hash', when, 'FIELDS', len(names), *names)
    if expired:
        sleep(0.05)


def _deadline(when, names, *flags):
    return (('JSON.PEXPIREAT', 'doc', when, *flags, 'PATHS', len(names), *[f'$.{n}' for n in names]),
            ('HPEXPIREAT', 'hash', when, *flags, 'FIELDS', len(names), *names))


def test_deadline_changes_publish_one_event_per_command():
    env = _env()
    conn = env.getConnection()
    conn.config_set('notify-keyspace-events', '')
    _both(conn, 'abk')
    env.assertEqual(conn.execute_command('JSON.PEXPIREAT', 'doc', FUTURE, 'PATHS', 1, '$.a'), [1])
    with _events(conn) as drain:
        for command, events in [
            (('JSON.PEXPIREAT', 'doc', FUTURE, 'PATHS', 2, '$.a', '$.b'), ['json.expire']),
            (('JSON.EXPIRE', 'doc', 100, 'PATHS', 2, '$.a', '$.missing'), ['json.expire']),
            (('JSON.PEXPIRE', 'doc', 100000, 'NX', 'PATHS', 2, '$.a', '$.missing'), []),
            (('JSON.EXPIREAT', 'doc', FUTURE // 1000, 'GT', 'PATHS', 1, '$.k'), []),
            (('JSON.PERSIST', 'doc', 'PATHS', 3, '$.a', '$.k', '$.missing'), ['json.persist']),
            (('JSON.PERSIST', 'doc', 'PATHS', 1, '$.a'), []),
            (('JSON.PTTL', 'doc', 'PATHS', 1, '$.b'), []),
        ]:
            conn.execute_command(*command)
            env.assertEqual(drain().get('doc', []), events, message=' '.join(map(str, command)))
        pipe = conn.pipeline(transaction=True)
        pipe.execute_command('JSON.PEXPIREAT', 'doc', FUTURE, 'PATHS', 1, '$.a')
        pipe.execute_command('JSON.PEXPIREAT', 'doc', FUTURE, 'PATHS', 1, '$.k')
        pipe.execute()
        env.assertEqual(drain().get('doc', []), ['json.expire', 'json.expire'], message='MULTI')


def test_removing_the_last_member_publishes_del():
    env = _env()
    conn = env.getConnection()
    with _events(conn) as drain:
        for document, command, events in [
            ('{"a":1,"k":1}', ('JSON.PEXPIREAT', 'doc', 1, 'PATHS', 2, '$.a', '$.missing'), ['json.del']),
            ('{"a":1,"k":1}', ('JSON.PEXPIREAT', 'doc', 1, 'XX', 'PATHS', 1, '$.a'), []),
            ('{"a":1}', ('JSON.PEXPIREAT', 'doc', 1, 'PATHS', 1, '$.a'), ['json.del', 'del']),
            ('{"a":1,"k":1}', ('JSON.DEL', 'doc', '$.a'), ['json.del']),
            ('{"a":1,"k":1}', ('JSON.DEL', 'doc', '$.missing'), []),
            ('{"a":1}', ('JSON.FORGET', 'doc', '$.a'), ['json.del', 'del']),
            ('{"a":1,"k":1}', ('JSON.DEL', 'doc'), ['json.del', 'del']),
            ('[1]', ('JSON.DEL', 'doc', '$[0]'), ['json.del', 'del']),
            ('1', ('JSON.DEL', 'doc', '$'), ['json.del', 'del']),
        ]:
            conn.delete('doc')
            conn.execute_command('JSON.SET', 'doc', '$', document)
            drain()
            conn.execute_command(*command)
            env.assertEqual(drain().get('doc', []), events, message=f'{document} {command}')
            env.assertEqual(conn.exists('doc'), 0 if 'del' in events else 1, message=f'{document} {command}')


def test_expiry_publishes_json_expired_before_the_command_event():
    env = _env()
    conn = env.getConnection()
    with _events(conn) as drain:
        for members, expired, command, events in [
            ('abk', 'ab', ('JSON.GET', 'doc'), ['json.expired']),
            ('abk', 'a', ('JSON.NUMINCRBY', 'doc', '$.k', 1), ['json.expired', 'json.numincrby']),
            ('abk', 'ab', ('JSON.PEXPIREAT', 'doc', FUTURE, 'PATHS', 1, '$.a'), ['json.expired']),
            ('ab', 'ab', ('JSON.GET', 'doc'), ['json.expired', 'del']),
            ('ab', 'ab', ('JSON.SET', 'doc', '$', '{}'), ['json.expired', 'del', 'json.set']),
            ('abk', 'ab', ('JSON.MGET', 'doc', '$.k'), []),
            ('abk', 'ab', ('JSON.PTTL', 'doc', 'PATHS', 1, '$.a'), []),
            ('abk', 'ab', ('JSON.PERSIST', 'doc', 'PATHS', 1, '$.a'), []),
        ]:
            _both(conn, members, expired)
            drain()
            conn.execute_command(*command)
            env.assertEqual(drain().get('doc', []), events, message=' '.join(map(str, command)))


def test_copy_publishes_json_expired_for_source_and_destination():
    env = _env()
    conn = env.getConnection()
    with _events(conn) as drain:
        _both(conn, 'ak', 'a')
        conn.execute_command('JSON.SET', 'dst', '$', '{"x":1,"y":1}')
        conn.execute_command('JSON.PEXPIRE', 'dst', 25, 'PATHS', 1, '$.x')
        sleep(0.05)
        drain()
        conn.execute_command('JSON.COPY', 'doc', '$.k', 'dst', '$.z')
        seen = drain()
        env.assertEqual(seen.get('doc', []), ['json.expired'])
        env.assertEqual(seen.get('dst', []), ['json.expired', 'json.copy'])


def test_stale_deadline_publishes_nothing():
    env = _env()
    conn = env.getConnection()
    with _events(conn) as drain:
        _both(conn, 'ak')
        conn.execute_command('JSON.PEXPIRE', 'doc', 25, 'PATHS', 1, '$.a')
        conn.execute_command('JSON.MSET', 'doc', '$', '{"k":1}')
        sleep(0.05)
        drain()
        env.assertEqual(conn.execute_command('JSON.GET', 'doc'), '{"k":1}')
        env.assertEqual(drain().get('doc', []), [])


def test_paused_primary_publishes_nothing():
    env = _env()
    if env.useSlaves or env.useAof:
        env.skip()
    conn = env.getConnection()
    with _events(conn) as drain:
        _both(conn, 'ak', 'a')
        drain()
        conn.execute_command('CLIENT', 'PAUSE', 5000, 'WRITE')
        try:
            env.assertEqual(conn.execute_command('JSON.GET', 'doc'), '{"k":1}')
            env.assertEqual(drain().get('doc', []), [])
        finally:
            conn.execute_command('CLIENT', 'UNPAUSE')


def test_active_expiration_publishes_in_the_keys_db():
    env = _env()
    with env.getConnection().client() as conn:
        conn.select(1)
        with _events(conn, db=1) as drain:
            for document, events in [('{"a":1,"k":1}', ['json.expired']), ('{"a":1}', ['json.expired', 'del'])]:
                conn.delete('doc')
                conn.execute_command('JSON.SET', 'doc', '$', document)
                conn.execute_command('JSON.PEXPIRE', 'doc', 25, 'PATHS', 1, '$.a')
                drain()
                conn.execute_command('CONFIG', 'SET', TIME_PERCENT, 5)
                try:
                    end = monotonic() + 3
                    while conn.execute_command('JSON.MGET', 'doc', '$.a') == ['[1]'] and monotonic() < end:
                        sleep(0.02)
                finally:
                    conn.execute_command('CONFIG', 'SET', TIME_PERCENT, 0)
                env.assertEqual(drain().get('doc', []), events, message=document)


def test_replica_publishes_what_it_replays():
    env = _env()
    if not env.useSlaves:
        env.skip()
    primary, replica = env.getConnection(), env.getSlaveConnection()
    with _events(primary) as on_primary, _events(replica) as on_replica:
        def step(command, primary_events, replica_events):
            primary.execute_command(*command)
            env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
            env.assertEqual(on_primary().get('doc', []), primary_events, message=f'primary: {command}')
            env.assertEqual(on_replica().get('doc', []), replica_events, message=f'replica: {command}')

        _both(primary, 'abk')
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        on_primary(), on_replica()
        step(('JSON.PEXPIREAT', 'doc', FUTURE, 'PATHS', 2, '$.a', '$.missing'), ['json.expire'], ['json.expire'])
        step(('JSON.PERSIST', 'doc', 'PATHS', 1, '$.a'), ['json.persist'], ['json.persist'])
        step(('JSON.PEXPIRE', 'doc', 25, 'PATHS', 2, '$.a', '$.b'), ['json.expire'], ['json.expire'])
        sleep(0.05)
        env.assertEqual(replica.execute_command('JSON.GET', 'doc'), '{"k":1}')
        env.assertEqual(on_replica().get('doc', []), [], message='replica read of hidden members')
        step(('JSON.GET', 'doc'), ['json.expired'], ['json.del', 'json.del'])
        original = replica.config_get('replica-read-only')['replica-read-only']
        replica.config_set('replica-read-only', 'no')
        try:
            env.assertEqual(replica.execute_command('JSON.PEXPIREAT', 'doc', 1, 'PATHS', 1, '$.k'), [1])
            env.assertEqual(on_replica().get('doc', []), ['json.expire'], message='past deadline on a writable replica')
            env.assertEqual(replica.execute_command('JSON.PEXPIREAT', 'doc', FUTURE, 'PATHS', 1, '$.k'), [-2])
            env.assertEqual(on_replica().get('doc', []), [], message='deadline command on a hidden member')
        finally:
            replica.config_set('replica-read-only', original)
        step(('JSON.PEXPIREAT', 'doc', 1, 'PATHS', 1, '$.k'), ['json.del', 'del'], ['json.del', 'del'])


def test_events_match_hash():
    env = _env()
    conn = env.getConnection()

    def check(seen, events, message):
        env.assertEqual(seen.get('doc', []), events, message=f'json: {message}')
        env.assertEqual([HASH_TO_JSON[e] for e in seen.get('hash', [])], events, message=f'hash: {message}')

    with _events(conn) as drain:
        for setup, commands, events in [
            (('abk',), _deadline(FUTURE, ['a', 'b']), ['json.expire']),
            (('abk',), _deadline(FUTURE, ['a', 'zz'], 'XX'), []),
            (('abk',), _deadline(FUTURE, ['a', 'zz']), ['json.expire']),
            (('abk', '', 'a'), (('JSON.PERSIST', 'doc', 'PATHS', 2, '$.a', '$.b'),
                                ('HPERSIST', 'hash', 'FIELDS', 2, 'a', 'b')), ['json.persist']),
            (('abk',), _deadline(1, ['a', 'b']), ['json.del']),
            (('a',), _deadline(1, ['a']), ['json.del', 'del']),
            (('abk', 'ab'), _deadline(FUTURE, ['a', 'b']), ['json.expired']),
            (('ab', 'ab'), _deadline(FUTURE, ['a', 'b']), ['json.expired', 'del']),
            (('abk',), (('JSON.DEL', 'doc', '$.a'), ('HDEL', 'hash', 'a')), ['json.del']),
            (('a',), (('JSON.DEL', 'doc', '$.a'), ('HDEL', 'hash', 'a')), ['json.del', 'del']),
        ]:
            _both(conn, *setup)
            drain()
            for command in commands:
                conn.execute_command(*command)
            check(drain(), events, f'{setup} {commands[0]}')
        for members, events in [('abk', ['json.expired']), ('ab', ['json.expired', 'del'])]:
            _both(conn, members, 'ab')
            drain()
            conn.execute_command('DEBUG', 'SET-ACTIVE-EXPIRE', 1)
            conn.execute_command('CONFIG', 'SET', TIME_PERCENT, 5)
            try:
                end = monotonic() + 3
                while (conn.hlen('hash') > len(members) - 2
                       or conn.execute_command('JSON.MGET', 'doc', '$.a') == ['[1]']) and monotonic() < end:
                    sleep(0.02)
            finally:
                conn.execute_command('CONFIG', 'SET', TIME_PERCENT, 0)
                conn.execute_command('DEBUG', 'SET-ACTIVE-EXPIRE', 0)
            check(drain(), events, f'active expiration of a and b in {members}')
