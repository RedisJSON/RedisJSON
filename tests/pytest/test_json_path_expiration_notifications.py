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
