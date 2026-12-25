from time import monotonic, sleep

from RLTest import Env

from common import TimeLimit, server_version_is_less_than
from docs_utils import _extract_docs_for_command, _kv_list_to_dict


CMD = 'JSON.PEXPIREAT'
FUTURE = 4102444800000
TIME_PERCENT = 'json-active-expire-time-percent'


def _lazy_only_env():
    return Env(decodeResponses=True, moduleArgs=f'{TIME_PERCENT} 0')


def test_json_pexpireat_compared_to_hash():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    env.cmd('JSON.SET', 'doc', '$', '{"a":1,"b":null,"author":{"name":"A"},"c":false}')
    env.cmd('HSET', 'hash', 'a', '1', 'b', '', 'author.name', 'A', 'c', '0')
    future = FUTURE
    cases = [
        (future, ('XX',), ['c'], [0], [0]),
        (future, ('GT',), ['c'], [0], [0]),
        (future, ('LT',), ['c'], [1], [1]),
        (future, (), ['a'], [1], [1]),
        (future, (), ['missing'], [-2], [-2]),
        (future, (), ['b', 'missing', 'author.name'], [1, -2, 1], [1, -2, 1]),
        (future, ('NX',), ['a', 'b'], [0, 0], [0, 0]),
        (future, ('XX',), ['author.name', 'missing'], [1, -2], [1, -2]),
        (future + 1, ('GT',), ['a', 'a'], [1, 0], [1, 0]),
        (future + 1, ('LT',), ['a', 'b'], [0, 0], [0, 0]),
        (future - 1, ('LT',), ['a', 'b'], [1, 1], [1, 1]),
        (0, (), ['a', 'b'], [2, 2], [2, 2]),
    ]
    for timestamp, flags, names, json_reply, hash_reply in cases:
        env.expect(CMD, 'doc', timestamp, *flags, 'PATHS', len(names),
                   *['$.' + name for name in names]).equal(json_reply)
        env.expect('HPEXPIREAT', 'hash', timestamp, *flags, 'FIELDS', len(names), *names).equal(hash_reply)
    for timestamp in (-1, 'abc'):
        for name in ('author.name', 'missing'):
            env.expect(CMD, 'doc', timestamp, 'PATHS', 1, '$.' + name).raiseError()
            env.expect('HPEXPIREAT', 'hash', timestamp, 'FIELDS', 1, name).raiseError()
    env.expect('JSON.GET', 'doc', '$.b').equal('[]')
    env.expect('HEXISTS', 'hash', 'b').equal(0)
    env.expect(CMD, 'missing', future, 'PATHS', 2, '$.a', '$.b').equal([-2, -2])
    env.expect('HPEXPIREAT', 'no-hash', future, 'FIELDS', 2, 'a', 'b').equal([-2, -2])
    env.expect('EXISTS', 'missing').equal(0)
    env.cmd('SET', 'string', 'unchanged')
    env.expect(CMD, 'string', future, 'PATHS', 1, '$.a').raiseError().contains('wrong Redis type')


def test_json_pexpire_and_pttl_match_hash():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    doc, hkey = '{ttl}:doc', '{ttl}:hash'
    env.expect('JSON.PEXPIRE', doc, 1000, 'PATHS', 1, '$.a.b').equal([-2])
    env.expect('JSON.PTTL', doc, 'PATHS', 1, '$.a.b').equal([-2])
    env.expect('JSON.SET', doc, '$', '{"a":{"b":null},"plain":1}').ok()
    env.expect('HSET', hkey, 'a.b', '', 'plain', 1).equal(2)
    for ttl, flag in [(60001, 'NX'), (120002, 'GT'), (60003, 'LT')]:
        env.expect('EVAL', """
            local t = redis.call('TIME')
            local now = t[1] * 1000 + math.floor(t[2] / 1000)
            local j = redis.call('JSON.PEXPIRE', KEYS[1], ARGV[1], ARGV[2], 'PATHS', 3, '$.a.b', '$.missing', '.a.b')
            local h = redis.call('HPEXPIRE', KEYS[2], ARGV[1], ARGV[2], 'FIELDS', 3, 'a.b', 'missing', 'a.b')
            local deadline = redis.call('JSON.PEXPIRETIME', KEYS[1], 'PATHS', 1, '$.a.b')[1]
            return {j, h, deadline - now,
                    redis.call('JSON.PTTL', KEYS[1], 'paths', 3, '$.a.b', '$.plain', '$.missing'),
                    redis.call('HPTTL', KEYS[2], 'FIELDS', 3, 'a.b', 'plain', 'missing')}
        """, 2, doc, hkey, ttl, flag).equal([[1, -2, 0], [1, -2, 0], ttl, [ttl, -1, -2], [ttl, -1, -2]])
    env.expect('JSON.PEXPIRE', doc, 0, 'XX', 'PATHS', 2, '$.a.b', '$.plain').equal([2, 0])
    env.expect('HPEXPIRE', hkey, 0, 'XX', 'FIELDS', 2, 'a.b', 'plain').equal([2, 0])
    env.expect('JSON.PTTL', doc, 'PATHS', 2, '$.a.b', '$.plain').equal([-2, -1])
    env.expect('JSON.GET', doc, '$.a').equal('[{}]')


def test_json_expire_and_ttl_match_hash():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    doc, hkey = '{ttl}:doc', '{ttl}:hash'
    env.expect('JSON.EXPIRE', doc, 60, 'PATHS', 1, '$.a').equal([-2])
    env.expect('JSON.TTL', doc, 'PATHS', 1, '$.a').equal([-2])
    env.expect('JSON.SET', doc, '$', '{"a":1,"b":2,"plain":3}').ok()
    env.expect('HSET', hkey, 'a', 1, 'b', 2, 'plain', 3).equal(3)
    env.expect('EVAL', """
        local j = redis.call('JSON.EXPIRE', KEYS[1], 60, 'NX', 'PATHS', 2, '$.a', '$.a')
        local h = redis.call('HEXPIRE', KEYS[2], 60, 'NX', 'FIELDS', 2, 'a', 'a')
        redis.call('JSON.PEXPIRE', KEYS[1], 60001, 'PATHS', 1, '$.b')
        redis.call('HPEXPIRE', KEYS[2], 60001, 'FIELDS', 1, 'b')
        return {j, h, redis.call('JSON.PTTL', KEYS[1], 'PATHS', 2, '$.a', '$.b'),
                redis.call('JSON.TTL', KEYS[1], 'PATHS', 4, '$.a', '$.b', '$.plain', '$.missing'),
                redis.call('HTTL', KEYS[2], 'FIELDS', 4, 'a', 'b', 'plain', 'missing')}
    """, 2, doc, hkey).equal([[1, 0], [1, 0], [60000, 60001], [60, 61, -1, -2], [60, 61, -1, -2]])
    env.expect('JSON.EXPIRE', doc, 0, 'XX', 'PATHS', 2, '$.a', '$.plain').equal([2, 0])
    env.expect('HEXPIRE', hkey, 0, 'XX', 'FIELDS', 2, 'a', 'plain').equal([2, 0])
    env.expect('JSON.TTL', doc, 'PATHS', 2, '$.a', '$.plain').equal([-2, -1])


def test_json_pexpire_validates_absolute_limit_before_mutation():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    script = """
        local t = redis.call('TIME')
        local now = t[1] * 1000 + math.floor(t[2] / 1000)
        return redis.call('JSON.PEXPIRE', KEYS[1], ARGV[1] - now, 'PATHS', 1, '$.a')
    """
    env.expect('EVAL', script, 1, 'doc', 70368744177663).equal([1])
    env.expect('EVAL', script, 1, 'doc', 70368744177664).raiseError().contains('invalid expire time')
    env.expect('JSON.EXPIRE', 'doc', 70368744177, 'PATHS', 1, '$.a').raiseError().contains('invalid expire time')
    for ttl in (-1, 9223372036854775807, '1.5', 'not-an-integer'):
        for cmd in ('JSON.EXPIRE', 'JSON.PEXPIRE'):
            env.expect(cmd, 'doc', ttl, 'PATHS', 1, '$.a').raiseError()
    env.expect('JSON.PEXPIRE', 'doc', 0, 'PATHS', 2, '$.a', '$[*]').raiseError()
    env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 1, '$.a').equal([70368744177663])


def test_json_expireat_matches_hash_and_compares_in_milliseconds():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":1,"b":2}').ok()
    env.expect('HSET', 'hash', 'a', 1, 'b', 2).equal(2)
    env.expect(CMD, 'doc', FUTURE + 1, 'PATHS', 1, '$.a').equal([1])
    env.expect('HPEXPIREAT', 'hash', FUTURE + 1, 'FIELDS', 1, 'a').equal([1])
    for seconds, flag, expected in [(FUTURE // 1000, 'GT', [0, 0, -2]),
                                    (FUTURE // 1000, 'LT', [1, 1, -2]),
                                    (0, 'NX', [0, 0, -2]), (0, 'XX', [2, 2, -2])]:
        env.expect('JSON.EXPIREAT', 'doc', seconds, flag, 'PATHS', 3, '$.a', '$.b', '$.missing').equal(expected)
        env.expect('HEXPIREAT', 'hash', seconds, flag, 'FIELDS', 3, 'a', 'b', 'missing').equal(expected)
        deadlines = env.cmd('HPEXPIRETIME', 'hash', 'FIELDS', 2, 'a', 'b')
        env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, '$.a', '$.b').equal(deadlines)
    env.expect('EXISTS', 'doc').equal(0)


def test_json_expireat_timestamp_bounds():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    env.expect('JSON.EXPIREAT', 'doc', 70368744177, 'PATHS', 1, '$.a').equal([1])
    for timestamp in (-1, 70368744178, 9223372036854775807, '1.5', 'not-an-integer'):
        env.expect('JSON.EXPIREAT', 'doc', timestamp, 'PATHS', 1, '$.a').raiseError()
    env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 1, '$.a').equal([70368744177000])


def test_expiretime_and_persist_match_hash():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    fields = ['a.b', 'plain', 'missing', 'a.b']
    paths = ["$['a.b']", '$.plain', '$.missing', "$['a.b']"]

    def compare(jcmd, hcmd, expected):
        hfe = env.cmd(hcmd, 'hash', 'FIELDS', len(fields), *fields)
        env.assertEqual(hfe, expected)
        env.expect(jcmd, 'doc', 'paths', len(paths), *paths).equal(hfe)

    compare('JSON.EXPIRETIME', 'HEXPIRETIME', [-2] * 4)
    compare('JSON.PEXPIRETIME', 'HPEXPIRETIME', [-2] * 4)
    compare('JSON.PERSIST', 'HPERSIST', [-2] * 4)
    env.expect('JSON.SET', 'doc', '$', '{"a.b":null,"a":{"b":2},"plain":1}').ok()
    env.cmd('HSET', 'hash', 'a.b', '', 'plain', 1)
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 2, paths[0], '$.a.b').equal([1, 1])
    env.expect('HPEXPIREAT', 'hash', FUTURE, 'FIELDS', 1, 'a.b').equal([1])
    compare('JSON.EXPIRETIME', 'HEXPIRETIME', [4102444800, -1, -2, 4102444800])
    compare('JSON.PEXPIRETIME', 'HPEXPIRETIME', [FUTURE, -1, -2, FUTURE])
    env.expect(CMD, 'doc', FUTURE + 1, 'PATHS', 1, paths[0]).equal([1])
    env.expect('HPEXPIREAT', 'hash', FUTURE + 1, 'FIELDS', 1, 'a.b').equal([1])
    compare('JSON.EXPIRETIME', 'HEXPIRETIME', [4102444801, -1, -2, 4102444801])
    compare('JSON.PEXPIRETIME', 'HPEXPIRETIME', [FUTURE + 1, -1, -2, FUTURE + 1])
    compare('JSON.PERSIST', 'HPERSIST', [1, -1, -2, -1])
    compare('JSON.EXPIRETIME', 'HEXPIRETIME', [-1, -1, -2, -1])
    compare('JSON.PEXPIRETIME', 'HPEXPIRETIME', [-1, -1, -2, -1])
    env.expect(CMD, 'doc', FUTURE - 1, 'PATHS', 1, '$.a').equal([1])
    env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, '$.a', '$.a.b').equal([FUTURE - 1, FUTURE])
    env.expect('JSON.PERSIST', 'doc', 'PATHS', 1, '$.a').equal([1])
    env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, '$.a', '$.a.b').equal([-1, FUTURE])
    env.expect('JSON.GET', 'doc', paths[0]).equal('[null]')


def test_expiration_metadata_commands_validate_before_persisting():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, '$.a').equal([1])
    env.expect('SET', 'string', 'not-json').equal(True)
    for cmd in ('JSON.PERSIST', 'JSON.EXPIRETIME', 'JSON.PEXPIRETIME', 'JSON.TTL', 'JSON.PTTL'):
        for args in [('FIELDS', 1, '$.a'), ('PATHS', 0, '$.a'), ('PATHS', 1, '$.a', '$.a'),
                     ('PATHS', 2, '$.a'), ('PATHS', 2, '$.a', '$[*]'), ('PATHS', 1, '$')]:
            env.expect(cmd, 'doc', *args).raiseError()
        for keyword in ('PATHS', 'invalid'):
            env.expect(cmd, 'string', keyword, 1, '$.a').raiseError().contains('wrong Redis type')
    env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 1, '$.a').equal([FUTURE])


def test_expiration_metadata_commands_hide_due_ancestors_without_sweeping():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":{"b":1}}').ok()
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, '$.a.b').equal([1])
    _expire_soon(env, 'doc', '$.a')
    for cmd in ('JSON.EXPIRETIME', 'JSON.PEXPIRETIME', 'JSON.TTL', 'JSON.PTTL', 'JSON.PERSIST'):
        env.expect(cmd, 'doc', 'PATHS', 2, '$.a', '$.a.b').equal([-2, -2])
        env.expect('EXISTS', 'doc').equal(1)
    env.expect('CONFIG', 'SET', TIME_PERCENT, 5).ok()
    try:
        _wait_for_active_deletion(env, env.getClusterConnectionIfNeeded(), 'doc')
    finally:
        env.cmd('CONFIG', 'SET', TIME_PERCENT, 0)


def test_persist_keeps_other_paths_scheduled():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"keep":1,"gone":2}').ok()
    env.expect('EVAL', """
        local t = redis.call('TIME')
        local now = t[1] * 1000 + math.floor(t[2] / 1000)
        redis.call('JSON.PEXPIREAT', KEYS[1], now + 25, 'PATHS', 1, '$.keep')
        redis.call('JSON.PEXPIREAT', KEYS[1], now + 50, 'PATHS', 1, '$.gone')
        return redis.call('JSON.PERSIST', KEYS[1], 'PATHS', 1, '$.keep')
    """, 1, 'doc').equal([1])
    env.expect('CONFIG', 'SET', TIME_PERCENT, 5).ok()
    try:
        with TimeLimit(3):
            while env.cmd('JSON.MGET', 'doc', '$.gone') != ['[]']:
                sleep(0.02)
        env.expect('JSON.MGET', 'doc', '$.keep').equal(['[1]'])
    finally:
        env.cmd('CONFIG', 'SET', TIME_PERCENT, 0)


def test_persist_replay_matches_hash_on_writable_replica():
    env = _lazy_only_env()
    if not env.useSlaves or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    primary, replica = env.getConnection(), env.getSlaveConnection()
    primary.execute_command('JSON.SET', 'doc', '$', '{"shared":1}')
    primary.execute_command('HSET', 'hash', 'shared', 1)
    primary.execute_command(CMD, 'doc', FUTURE, 'PATHS', 1, '$.shared')
    primary.execute_command('HPEXPIREAT', 'hash', FUTURE, 'FIELDS', 1, 'shared')
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
    original = replica.config_get('replica-read-only')['replica-read-only']
    replica.config_set('replica-read-only', 'no')
    try:
        replica.execute_command('JSON.SET', 'doc', '$.local', '2')
        replica.execute_command('HSET', 'hash', 'local', 2)
        replica.execute_command(CMD, 'doc', FUTURE, 'PATHS', 1, '$.local')
        replica.execute_command('HPEXPIREAT', 'hash', FUTURE, 'FIELDS', 1, 'local')
        env.assertEqual(primary.execute_command('HPERSIST', 'hash', 'FIELDS', 1, 'local'), [-2])
        env.assertEqual(primary.execute_command('JSON.PERSIST', 'doc', 'PATHS', 1, '$.local'), [-2])
        primary.set('barrier', '1')
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        hfe = replica.execute_command('HPEXPIRETIME', 'hash', 'FIELDS', 1, 'local')
        env.assertEqual(hfe, [FUTURE])
        env.assertEqual(replica.execute_command('JSON.PEXPIRETIME', 'doc', 'PATHS', 1, '$.local'), hfe)
        env.assertEqual(replica.execute_command(CMD, 'doc', 1, 'PATHS', 1, '$.shared'), [1])
        env.assertEqual(replica.execute_command('HPEXPIREAT', 'hash', 1, 'FIELDS', 1, 'shared'), [1])
        hfe = primary.execute_command('HPERSIST', 'hash', 'FIELDS', 2, 'shared', 'local')
        env.assertEqual(hfe, [1, -2])
        env.assertEqual(primary.execute_command('JSON.PERSIST', 'doc', 'PATHS', 2, '$.shared', '$.local'), hfe)
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        env.assertEqual(replica.execute_command('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, '$.shared', '$.local'), [-1, FUTURE])
        env.assertEqual(replica.execute_command('HPEXPIRETIME', 'hash', 'FIELDS', 2, 'shared', 'local'), [-1, FUTURE])
        env.assertEqual(replica.execute_command(CMD, 'doc', 1, 'PATHS', 1, '$.local'), [1])
        env.assertEqual(replica.execute_command('HPEXPIREAT', 'hash', 1, 'FIELDS', 1, 'local'), [1])
        for jcmd, hcmd in [('JSON.PEXPIRETIME', 'HPEXPIRETIME'), ('JSON.PERSIST', 'HPERSIST')]:
            hfe = replica.execute_command(hcmd, 'hash', 'FIELDS', 1, 'local')
            env.assertEqual(hfe, [-2])
            env.assertEqual(replica.execute_command(jcmd, 'doc', 'PATHS', 1, '$.local'), hfe)
        now, *boundary = replica.execute_command('EVAL', """
            local t = redis.call('TIME')
            local now = t[1] * 1000 + math.floor(t[2] / 1000)
            redis.call('JSON.PEXPIREAT', KEYS[1], now, 'PATHS', 1, '$.shared')
            redis.call('HPEXPIREAT', KEYS[2], now, 'FIELDS', 1, 'shared')
            return {now, redis.call('JSON.PEXPIRETIME', KEYS[1], 'PATHS', 1, '$.shared'),
                    redis.call('HPEXPIRETIME', KEYS[2], 'FIELDS', 1, 'shared'),
                    redis.call('JSON.PTTL', KEYS[1], 'PATHS', 1, '$.shared'),
                    redis.call('HPTTL', KEYS[2], 'FIELDS', 1, 'shared'),
                    redis.call('JSON.OBJKEYS', KEYS[1], '.'),
                    redis.call('HKEYS', KEYS[2]),
                    redis.call('JSON.PERSIST', KEYS[1], 'PATHS', 1, '$.shared'),
                    redis.call('HPERSIST', KEYS[2], 'FIELDS', 1, 'shared')}
        """, 2, 'doc', 'hash')
        env.assertEqual(boundary, [[now], [now], [0], [0], ['shared'], ['shared'], [1], [1]])
        now, nested = replica.execute_command('EVAL', """
            local t = redis.call('TIME')
            local now = t[1] * 1000 + math.floor(t[2] / 1000)
            redis.call('JSON.SET', KEYS[1], '$.nest', '{"c":1}')
            redis.call('JSON.PEXPIREAT', KEYS[1], now, 'PATHS', 1, '$.nest')
            return {now, redis.call('JSON.PEXPIRETIME', KEYS[1], 'PATHS', 2, '$.nest', '$.nest.c')}
        """, 1, 'doc')
        env.assertEqual(nested, [now, -1])
    finally:
        replica.config_set('replica-read-only', original)


def test_persist_survives_aof_reload_without_reviving_rejected_paths():
    env = _lazy_only_env()
    if not env.useAof or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"keep":1,"gone":2,"solo":3}').ok()
    env.expect('HSET', 'hash', 'keep', 1, 'gone', 2, 'solo', 3).equal(3)
    env.expect('DEBUG', 'SET-ACTIVE-EXPIRE', 0).ok()
    try:
        env.expect('EVAL', """
            local t = redis.call('TIME')
            local now = t[1] * 1000 + math.floor(t[2] / 1000)
            return {
                redis.call('JSON.PEXPIREAT', KEYS[1], now + 1000, 'PATHS', 2, '$.keep', '$.solo'),
                redis.call('HPEXPIREAT', KEYS[2], now + 1000, 'FIELDS', 2, 'keep', 'solo'),
                redis.call('JSON.PEXPIREAT', KEYS[1], now + 25, 'PATHS', 1, '$.gone'),
                redis.call('HPEXPIREAT', KEYS[2], now + 25, 'FIELDS', 1, 'gone')
            }
        """, 2, 'doc', 'hash').equal([[1, 1], [1, 1], [1], [1]])
        env.expect('JSON.PERSIST', 'doc', 'PATHS', 1, '$.solo').equal([1])
        env.expect('HPERSIST', 'hash', 'FIELDS', 1, 'solo').equal([1])
        sleep(0.05)
        env.expect('JSON.PERSIST', 'doc', 'PATHS', 2, '$.keep', '$.gone').equal([1, -2])
        env.expect('HPERSIST', 'hash', 'FIELDS', 2, 'keep', 'gone').equal([1, -2])
        env.expect('JSON.MGET', 'doc', '$.gone').equal(['[2]'])
        env.expect('HLEN', 'hash').equal(3)
        sleep(1)
        env.expect('DEBUG', 'LOADAOF').ok()
        deadlines = env.cmd('JSON.PEXPIRETIME', 'doc', 'PATHS', 3, '$.solo', '$.keep', '$.gone')
        env.assertEqual(deadlines, [-1, -1, -2])
        env.expect('HPEXPIRETIME', 'hash', 'FIELDS', 3, 'solo', 'keep', 'gone').equal(deadlines)
        env.expect('JSON.GET', 'doc', '$.keep').equal('[1]')
        env.expect('JSON.GET', 'doc', '$.solo').equal('[3]')
        env.expect('JSON.GET', 'doc', '$.gone').equal('[]')
        env.expect('HMGET', 'hash', 'keep', 'solo', 'gone').equal(['1', '3', None])
    finally:
        env.cmd('DEBUG', 'SET-ACTIVE-EXPIRE', 1)


def test_past_deadline_deletes_immediately_in_request_order():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":{"b":1},"last":2}').ok()
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, '$.a.b').equal([1])
    env.expect(CMD, 'doc', 0, 'NX', 'PATHS', 2, '$.a.b', '$.missing').equal([0, -2])
    env.expect(CMD, 'doc', 0, 'PATHS', 3, '$.a', '$.a.b', '$.a').equal([2, -2, -2])
    env.expect('JSON.MGET', 'doc', '$').equal(['[{"last":2}]'])
    env.expect('JSON.SET', 'doc', '$.a', '{"b":3}').ok()
    env.expect(CMD, 'doc', 0, 'XX', 'PATHS', 1, '$.a.b').equal([0])
    env.expect(CMD, 'doc', 0, 'PATHS', 1, '$.a.b').equal([2])
    env.expect('JSON.MGET', 'doc', '$.a').equal(['[{}]'])
    env.expect('EVAL', """
        local t = redis.call('TIME')
        local now = t[1] * 1000 + math.floor(t[2] / 1000)
        return redis.call('JSON.PEXPIREAT', KEYS[1], now, 'LT', 'PATHS', 3, '$.last', '$.a', '$.a')
    """, 1, 'doc').equal([2, 2, -2])
    env.expect('EXISTS', 'doc').equal(0)
    if env.useAof and not env.isCluster():
        _schedule(env, env.getConnection(), 'pending')
        env.expect('DEBUG', 'LOADAOF').ok()
        env.expect('EXISTS', 'doc').equal(0)
        env.expect('EXISTS', 'pending').equal(1)


def test_exact_deadline_millisecond_matches_hash_on_primary():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    doc, hkey = '{ms}:doc', '{ms}:hash'
    sampled, mismatches = False, []
    for _ in range(20):
        env.expect('JSON.SET', doc, '$', '{"a":1,"keep":2}').ok()
        env.cmd('HSET', hkey, 'a', 1, 'keep', 2)
        deadline = env.cmd('EVAL', """
            local t = redis.call('TIME')
            local deadline = t[1] * 1000 + math.floor(t[2] / 1000) + 20
            redis.call('JSON.PEXPIREAT', KEYS[1], deadline, 'PATHS', 1, '$.a')
            redis.call('HPEXPIREAT', KEYS[2], deadline, 'FIELDS', 1, 'a')
            return deadline
        """, 2, doc, hkey)
        now = 0
        while now <= deadline:
            now, jkeys, hkeys, jpe, hfe = env.cmd('EVAL', """
                local t = redis.call('TIME')
                return {t[1] * 1000 + math.floor(t[2] / 1000),
                        redis.call('JSON.OBJKEYS', KEYS[1], '.'),
                        redis.call('HKEYS', KEYS[2]),
                        redis.call('JSON.PEXPIREAT', KEYS[1], ARGV[1], 'PATHS', 1, '$.a'),
                        redis.call('HPEXPIREAT', KEYS[2], ARGV[1], 'FIELDS', 1, 'a')}
            """, 2, doc, hkey, deadline)
            if now <= deadline and (sorted(jkeys), jpe) != (sorted(hkeys), hfe):
                mismatches.append((now - deadline, jkeys, hkeys, jpe, hfe))
            sampled = sampled or now == deadline
        if sampled:
            break
    env.assertEqual(mismatches, [])


def test_json_pexpireat_member_identity_and_atomic_validation():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    env.cmd('JSON.SET', 'doc', '$', '{"a":{"b":null},"a.b":false}')
    for bad in ('$', '$.*', '$.a[*]', '$.a[?(@.b==false)]', '$[0]', '$[-1]',
                '$[0:2]', '$..b', "$['a','b']", '$.a + 1'):
        env.expect(CMD, 'doc', 1, 'PATHS', 2, '$.a.b', bad).raiseError()
    env.expect(CMD, 'doc', FUTURE, 'nx', 'paths', 3, '.a.b', "$['a']['b']", "$['a.b']").equal([1, 0, 1])
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, '$.a.b', 'xx').equal([1])


def test_json_pexpireat_persistence():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    key, dest = '{doc}:src', '{doc}:dst'
    env.cmd('JSON.SET', key, '$', '{"a":1,"b":2,"c":3}')
    for timestamp, path in [(30, '$.a'), (10, '$.b'), (20, '$.c'), (5, '$.a'), (40, '$.b')]:
        env.expect(CMD, key, FUTURE + timestamp, 'PATHS', 1, path).equal([1])
    env.expect('EVAL', "return redis.call('RESTORE',KEYS[2],0,redis.call('DUMP',KEYS[1]))", 2, key, dest).ok()
    env.expect(CMD, dest, FUTURE + 20, 'GT', 'PATHS', 3, '$.a', '$.b', '$.c').equal([1, 0, 0])
    env.cmd('DEL', dest)
    env.expect('COPY', key, dest).equal(1)
    env.expect(CMD, dest, FUTURE + 35, 'LT', 'PATHS', 3, '$.a', '$.b', '$.c').equal([0, 1, 0])
    env.expect(CMD, key, FUTURE + 40, 'LT', 'PATHS', 1, '$.b').equal([0])


def test_json_pexpireat_native_metadata_format():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    key, dest = '{native}:src', '{native}:dst'
    env.cmd('JSON.SET', key, '$', '{"a":{"b":1},"a.b":2}')
    env.expect(CMD, key, FUTURE + 12, 'PATHS', 1, "$['a.b']").equal([1])
    env.expect(CMD, key, FUTURE + 7, 'PATHS', 1, '$.a.b').equal([1])
    payload = env.cmd('DUMP', key, NEVER_DECODE=True)
    uint, string = b'\x02', b'\x05'
    entries = (uint + b'\x02' +
               uint + b'\x81' + (FUTURE + 7).to_bytes(8, 'big') + uint + b'\x02' + string + b'\x01a' + string + b'\x01b' +
               uint + b'\x81' + (FUTURE + 12).to_bytes(8, 'big') + uint + b'\x01' + string + b'\x03a.b')
    env.assertContains(entries + b'\x00', payload)
    env.expect('RESTORE', dest, 0, payload).ok()
    env.expect(CMD, dest, FUTURE + 10, 'GT', 'PATHS', 2, '$.a.b', "$['a.b']").equal([1, 0])


def test_json_del_forgets_only_deadlines_in_deleted_subtrees():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":{"b":{"c":1},"d":2},"a.b":3}').ok()
    paths = ['$.a', '$.a.b', '$.a.b.c', '$.a.d', "$['a.b']"]
    env.expect(CMD, 'doc', FUTURE, 'PATHS', len(paths), *paths).equal([1] * len(paths))
    env.expect('JSON.DEL', 'doc', '$.a.missing').equal(0)
    env.expect('JSON.DEL', 'doc', '$.a.*').equal(2)
    env.expect('JSON.SET', 'doc', '$.a.b', '{"c":4}').ok()
    env.expect('JSON.SET', 'doc', '$.a.d', '5').ok()
    env.expect(CMD, 'doc', FUTURE, 'XX', 'PATHS', len(paths), *paths).equal([1, 0, 0, 0, 1])
    env.expect('JSON.FORGET', 'doc', "$['a.b']").equal(1)
    env.expect('JSON.SET', 'doc', "$['a.b']", '6').ok()
    env.expect(CMD, 'doc', FUTURE, 'NX', 'PATHS', 1, "$['a.b']").equal([1])


def test_json_del_missing_literal_forgets_only_its_exact_deadline():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"user":{"name":1}}').ok()
    paths = ['$.user', '$.user.name']
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 2, *paths).equal([1, 1])
    env.expect('JSON.SET', 'doc', '$', '{}').ok()
    if env.useSlaves and not env.isCluster():
        env.expect('WAIT', 1, 10000).equal(1)
    env.expect('JSON.DEL', 'doc', '$..name').equal(0)
    env.expect('JSON.DEL', 'doc', '.user').equal(0)
    env.expect('EXISTS', 'doc').equal(1)
    env.expect('JSON.SET', 'doc', '$.user', '{"name":2}').ok()
    if env.useAof and not env.isCluster():
        env.expect('DEBUG', 'LOADAOF').ok()
    env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, *paths).equal([-1, FUTURE])
    if env.useSlaves and not env.isCluster():
        env.expect('WAIT', 1, 10000).equal(1)
        replica = env.getSlaveConnection()
        env.assertEqual(replica.execute_command('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, *paths), [-1, FUTURE])


def test_json_del_does_not_confuse_array_indices_with_member_deadlines():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":{"0":1}}').ok()
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, "$.a['0']").equal([1])
    env.expect('JSON.SET', 'doc', '$.a', '[2]').ok()
    env.expect('JSON.DEL', 'doc', '$.a[1]').equal(0)
    env.expect('JSON.DEL', 'doc', '$.a[0]').equal(1)
    env.expect('JSON.SET', 'doc', '$.a', '{"0":3}').ok()
    env.expect(CMD, 'doc', FUTURE, 'XX', 'PATHS', 1, "$.a['0']").equal([1])


def _wait_for_active_deletion(env, conn, key):
    end = monotonic() + 3
    while conn.exists(key) and monotonic() < end:
        sleep(0.02)
    env.assertEqual(conn.exists(key), 0)


def _expire_soon(env, key, *paths, conn=None):
    conn = conn or env.getClusterConnectionIfNeeded()
    env.assertEqual(conn.execute_command('JSON.PEXPIRE', key, 25, 'PATHS', len(paths), *paths), [1] * len(paths))
    sleep(0.05)


def _schedule(env, conn, key, deadline=None):
    env.assertOk(conn.execute_command('JSON.SET', key, '$', '{"a":1}'))
    if deadline is None:
        _expire_soon(env, key, '$.a', conn=conn)
    else:
        env.assertEqual(conn.execute_command(CMD, key, deadline, 'PATHS', 1, '$.a'), [1])


def test_active_expiration_follows_rename_copy_and_restore():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    conn = env.getClusterConnectionIfNeeded()
    src, copy, restored, renamed, keep = [b'{jpe}\x00' + bytes([c]) for c in range(250, 255)]
    _schedule(env, conn, src)
    for dest in (copy, restored, renamed, keep):
        _schedule(env, conn, dest, FUTURE)
    env.expect('RENAMENX', src, keep).equal(0)
    env.expect('COPY', src, keep).equal(0)
    payload = env.cmd('DUMP', src, NEVER_DECODE=True)
    env.expect('RESTORE', keep, 0, payload).raiseError().contains('BUSYKEY')
    failed = b'{jpe}:failed'
    _schedule(env, conn, failed)
    env.expect('RESTORE', failed, 0, b'bad', 'REPLACE').raiseError()
    env.expect('COPY', src, copy, 'REPLACE').equal(1)
    env.expect('RESTORE', restored, 0, payload, 'REPLACE').ok()
    env.expect('RENAME', src, renamed).equal(True)
    env.expect('JSON.SET', src, '$', '{"a":1}').ok()
    try:
        env.expect('CONFIG', 'SET', TIME_PERCENT, 5).ok()
        for dest in (copy, restored, renamed, failed):
            _wait_for_active_deletion(env, conn, dest)
        env.expect('EXISTS', src, keep).equal(2)
    finally:
        env.cmd('CONFIG', 'SET', TIME_PERCENT, 0)


def test_active_expiration_follows_move_swap_and_flushdb():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    if env.isCluster():
        env.skip()
    with env.getConnection().client() as conn:
        try:
            _schedule(env, conn, 'move')
            _schedule(env, conn, 'copy')
            env.assertEqual(conn.execute_command('MOVE', 'move', 1), 1)
            env.assertEqual(conn.execute_command('COPY', 'copy', 'copy', 'DB', 1), 1)
            conn.flushdb(asynchronous=True)
            conn.select(2)
            _schedule(env, conn, 'swap')
            conn.execute_command('SWAPDB', 1, 2)
            conn.execute_command('SWAPDB', 2, 2)
            env.assertEqual(conn.exists('move', 'copy'), 2)
            conn.select(1)
            env.assertEqual(conn.exists('swap'), 1)
            conn.config_set(TIME_PERCENT, 5)
            _wait_for_active_deletion(env, conn, 'swap')
            conn.select(2)
            for key in ('move', 'copy'):
                _wait_for_active_deletion(env, conn, key)
        finally:
            conn.config_set(TIME_PERCENT, 0)
            conn.select(0)


def test_active_expiration_does_not_follow_unlinked_keys_into_replacements():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    conn = env.getClusterConnectionIfNeeded()
    keys = ['{jpe}:del', '{jpe}:unlink', '{jpe}:expire', '{jpe}:overwrite']
    for key in keys:
        _schedule(env, conn, key)
    env.expect('DEL', keys[0]).equal(1)
    env.expect('UNLINK', keys[1]).equal(1)
    conn.pexpire(keys[2], 1)
    _wait_for_active_deletion(env, conn, keys[2])
    conn.set(keys[3], 'replacement')
    for key in keys[:3]:
        env.expect('JSON.SET', key, '$', '{"a":2}').ok()
    _schedule(env, conn, '{jpe}:due')
    try:
        env.expect('CONFIG', 'SET', TIME_PERCENT, 5).ok()
        _wait_for_active_deletion(env, conn, '{jpe}:due')
        env.assertEqual(conn.exists(*keys), len(keys))
        env.assertEqual(conn.get(keys[3]), 'replacement')
    finally:
        env.cmd('CONFIG', 'SET', TIME_PERCENT, 0)


def test_active_expiration_after_eviction_and_key_reuse():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    if env.isCluster() or env.useSlaves:
        env.skip()
    conn = env.getConnection()
    key = 'evicted'
    _schedule(env, conn, key, FUTURE)
    conn.pexpire(key, 60000)
    cap = conn.config_get('maxmemory')['maxmemory']
    policy = conn.config_get('maxmemory-policy')['maxmemory-policy']
    evicted = conn.info('stats')['evicted_keys']
    try:
        conn.config_set('maxmemory-policy', 'volatile-ttl')
        conn.config_set('maxmemory', 1)
        _wait_for_active_deletion(env, conn, key)
        env.assertGreater(conn.info('stats')['evicted_keys'], evicted)
    finally:
        conn.config_set('maxmemory', cap)
        conn.config_set('maxmemory-policy', policy)
    _schedule(env, conn, key)
    try:
        conn.config_set(TIME_PERCENT, 5)
        _wait_for_active_deletion(env, conn, key)
    finally:
        conn.config_set(TIME_PERCENT, 0)


def test_active_expiration_rebuilds_from_rdb():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    if env.isCluster() or env.useSlaves:
        env.skip()
    conn = env.getConnection()
    key = b'doc\x00\xff'
    _schedule(env, conn, key)
    env.expect('SAVE').equal(True)
    env.cmd('JSON.DEL', key)
    env.expect('EXISTS', key).equal(0)
    env.expect('DEBUG', 'RELOAD', 'NOSAVE').ok()
    env.expect('EXISTS', key).equal(1)
    try:
        conn.config_set(TIME_PERCENT, 5)
        _wait_for_active_deletion(env, conn, key)
    finally:
        conn.config_set(TIME_PERCENT, 0)


def test_active_expiration_after_full_resync_and_promotion():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    if not env.useSlaves or env.isCluster():
        env.skip()
    primary, replica = env.getConnection(), env.getSlaveConnection()
    port = primary.info('server')['tcp_port']
    delay = primary.config_get('repl-diskless-sync-delay')['repl-diskless-sync-delay']
    read_only = replica.config_get('replica-read-only')['replica-read-only']
    try:
        primary.config_set('repl-diskless-sync-delay', 0)
        replica.execute_command('REPLICAOF', 'NO', 'ONE')
        _schedule(env, replica, 'old-dataset')
        _schedule(env, primary, 'snapshot')
        primary.execute_command('DEBUG', 'CHANGE-REPL-ID')
        full_syncs = primary.info('stats')['sync_full']
        replica.execute_command('REPLICAOF', '127.0.0.1', port)
        with TimeLimit(30):
            while (primary.info('stats')['sync_full'] == full_syncs or
                   replica.info('replication')['master_link_status'] != 'up'):
                sleep(0.05)
        env.assertEqual(replica.exists('old-dataset'), 0)
        replica.config_set('replica-read-only', 'no')
        _schedule(env, replica, 'local')
        replica.config_set('replica-read-only', 'yes')
        replica.config_set(TIME_PERCENT, 5)
        sleep(0.3)
        env.assertEqual(replica.exists('snapshot', 'local'), 2)
        replica.execute_command('REPLICAOF', 'NO', 'ONE')
        for key in ('snapshot', 'local'):
            _wait_for_active_deletion(env, replica, key)
        env.assertEqual(primary.exists('snapshot'), 1)
    finally:
        replica.config_set('replica-read-only', read_only)
        replica.config_set(TIME_PERCENT, 0)
        replica.execute_command('REPLICAOF', '127.0.0.1', port)
        primary.config_set('repl-diskless-sync-delay', delay)


def test_active_expiration_deletes_an_untouched_key():
    env = Env(decodeResponses=True)
    env.skipOnVersionSmaller('8.6')
    key = b'doc\x00\xff'
    conn = env.getClusterConnectionIfNeeded()
    env.expect('JSON.SET', key, '$', r'{"a":1,"b\u0000":2}').ok()
    env.expect(CMD, key, FUTURE, 'PATHS', 1, '$.a').equal([1])
    if env.useSlaves and not env.isCluster():
        env.assertEqual(conn.execute_command('WAIT', 1, 10000), 1)
        env.assertEqual(env.getSlaveConnection().exists(key), 1)
    _expire_soon(env, key, '$.a', "$['b\x00']", conn=conn)
    _wait_for_active_deletion(env, conn, key)
    if env.useSlaves and not env.isCluster():
        _wait_for_active_deletion(env, env.getSlaveConnection(), key)
    if env.useAof and not env.isCluster():
        original = conn.config_get(TIME_PERCENT)[TIME_PERCENT]
        conn.config_set(TIME_PERCENT, 0)
        try:
            env.expect('DEBUG', 'LOADAOF').ok()
            env.expect('EXISTS', key).equal(0)
        finally:
            conn.config_set(TIME_PERCENT, original)


def test_active_expiration_skips_inaccessible_slot_and_retries_it():
    env = _lazy_only_env()
    if not env.isCluster() or env.shardsCount != 1:
        env.skip()
    env.skipOnVersionSmaller('8.6')
    conn = env.getConnection()
    blocked, accessible = '{blocked}:doc', '{accessible}:doc'
    slot = conn.execute_command('CLUSTER', 'KEYSLOT', blocked)
    _schedule(env, conn, blocked)
    _schedule(env, conn, accessible)
    coverage = conn.config_get('cluster-require-full-coverage')['cluster-require-full-coverage']
    try:
        conn.config_set('cluster-require-full-coverage', 'no')
        conn.execute_command('CLUSTER', 'DELSLOTS', slot)
        try:
            conn.config_set(TIME_PERCENT, 5)
            _wait_for_active_deletion(env, conn, accessible)
        finally:
            conn.config_set(TIME_PERCENT, 0)
            conn.execute_command('CLUSTER', 'ADDSLOTS', slot)
        env.assertEqual(conn.exists(blocked), 1)
        conn.config_set(TIME_PERCENT, 5)
        _wait_for_active_deletion(env, conn, blocked)
    finally:
        conn.config_set(TIME_PERCENT, 0)
        conn.config_set('cluster-require-full-coverage', coverage)


def test_active_expiration_resumes_in_each_db():
    env = _lazy_only_env()
    if env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    with env.getConnection().client() as conn:
        try:
            for db in (0, 1):
                conn.select(db)
                _schedule(env, conn, 'doc')
            for db in (0, 1):
                conn.select(db)
                env.assertEqual(conn.exists('doc'), 1)
            conn.config_set(TIME_PERCENT, 5)
            for db in (0, 1):
                conn.select(db)
                _wait_for_active_deletion(env, conn, 'doc')
        finally:
            conn.select(0)
            conn.config_set(TIME_PERCENT, 0)


def test_active_expiration_does_not_delete_replica_local_deadlines():
    env = Env(decodeResponses=True)
    if not env.useSlaves or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    primary, replica = env.getConnection(), env.getSlaveConnection()
    primary.execute_command('JSON.SET', 'local', '$', '{"a":1}')
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
    original = replica.config_get('replica-read-only')['replica-read-only']
    replica.config_set('replica-read-only', 'no')
    try:
        env.assertEqual(replica.execute_command(CMD, 'local', 0, 'PATHS', 1, '$.a'), [1])
        sleep(0.4)
        env.assertEqual(replica.exists('local'), 1)
        env.assertEqual(replica.execute_command('JSON.OBJLEN', 'local'), 1)
    finally:
        replica.config_set('replica-read-only', original)


def test_lazy_expiration_sweeps_due_siblings_and_keeps_future_deadlines():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":1,"b.c":2,"keep":3}').ok()
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, '$.keep').equal([1])
    _expire_soon(env, 'doc', '$.a', "$['b.c']")
    env.expect('JSON.GET', 'doc').equal('{"keep":3}')
    env.expect(CMD, 'doc', FUTURE, 'XX', 'PATHS', 1, '$.keep').equal([1])
    env.expect('JSON.SET', 'doc', '$.a', '4', 'NX').ok()
    env.expect(CMD, 'doc', FUTURE, 'XX', 'PATHS', 1, '$.a').equal([0])


def test_write_pause_hides_expired_members_without_sweeping():
    env = _lazy_only_env()
    if env.isCluster() or env.useSlaves or env.useAof:
        env.skip()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"old":1,"keep":2}').ok()
    _expire_soon(env, 'doc', '$.old')
    payload = env.cmd('DUMP', 'doc', NEVER_DECODE=True)
    env.expect('CLIENT', 'PAUSE', 5000, 'WRITE').ok()
    try:
        env.expect('JSON.MGET', 'doc', '$.old').equal(['[]'])
        env.expect('JSON.GET', 'doc').equal('{"keep":2}')
        env.assertEqual(env.cmd('DUMP', 'doc', NEVER_DECODE=True), payload)
    finally:
        env.cmd('CLIENT', 'UNPAUSE')
    env.expect('JSON.GET', 'doc').equal('{"keep":2}')
    env.assertNotEqual(env.cmd('DUMP', 'doc', NEVER_DECODE=True), payload)


def test_lazy_expiration_deletes_key_only_when_sweep_empties_root():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":{"b":1}}').ok()
    _expire_soon(env, 'doc', '$.a.b')
    env.expect('JSON.GET', 'doc').equal('{"a":{}}')
    _expire_soon(env, 'doc', '$.a')
    env.expect('JSON.GET', 'doc').equal(None)
    env.expect('EXISTS', 'doc').equal(0)

    env.expect('JSON.SET', 'doc', '$', '{"a":1}').ok()
    _expire_soon(env, 'doc', '$.a')
    env.expect('JSON.MSET', 'doc', '$', '{}').ok()
    env.expect('JSON.GET', 'doc').equal('{}')


def test_lazy_expiration_precedes_single_key_commands():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    for command, reply in [
        (('JSON.SET', 'doc', '$.a', '2', 'NX'), 'OK'),
        (('JSON.FORGET', 'doc', '$.a'), 0),
        (('JSON.DEBUG', 'mEmOrY', 'doc', '$.a'), []),
        ((CMD, 'doc', FUTURE, 'PATHS', 1, '$.a'), [-2]),
    ]:
        env.expect('JSON.SET', 'doc', '$', '{"a":1,"keep":2}').ok()
        _expire_soon(env, 'doc', '$.a')
        env.expect(*command).equal(reply)


def test_json_copy_sweeps_source_and_destination_before_nx():
    from test_json_copy import copy_response

    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    for src, dst in [('{copy}:src', '{copy}:dst'), ('{copy}:same', '{copy}:same')]:
        for key in dict.fromkeys((src, dst)):
            env.expect('JSON.SET', key, '$', '{"value":{"live":1,"due":2},"target":0}').ok()
            _expire_soon(env, key, '$.value.due', '$.target')
        env.expect('JSON.COPY', src, '$.value', dst, '$.target', 'NX').equal(
            copy_response(env, [("$['target']", '{"live":1}')]))
        if env.useAof and not env.isCluster():
            env.expect('DEBUG', 'LOADAOF').ok()
        env.expect('JSON.MGET', dst, '$.target').equal(['[{"live":1}]'])
        if env.useSlaves and not env.isCluster():
            env.expect('WAIT', 1, 10000).equal(1)
            env.assertEqual(env.getSlaveConnection().execute_command('JSON.GET', dst, '$.target'), '[{"live":1}]')


def test_json_copy_filters_replica_local_expiry_only_for_client_commands():
    from unittest import TestCase
    from redis.exceptions import ResponseError
    from test_json_copy import copy_response

    env = _lazy_only_env()
    if not env.useSlaves or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    primary, replica = env.getConnection(), env.getSlaveConnection()
    primary.execute_command('JSON.SET', 'src', '$', '{"live":1,"old":2}')
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
    original = replica.config_get('replica-read-only')['replica-read-only']
    replica.config_set('replica-read-only', 'no')
    try:
        env.assertEqual(replica.execute_command(CMD, 'src', 1, 'PATHS', 1, '$.old'), [1])
        env.assertEqual(replica.execute_command('JSON.GET', 'src'), '{"live":1}')
        payload = replica.execute_command('DUMP', 'src', NEVER_DECODE=True)
        reply = replica.execute_command('JSON.COPY', 'src', '$', 'dst', '$')
        env.assertEqual(reply, copy_response(env, [('$', '{"live":1}')]))
        env.assertEqual(replica.execute_command('JSON.GET', 'dst'), '{"live":1}')
        with TestCase().assertRaisesRegex(ResponseError, 'source path does not exist'):
            replica.execute_command('JSON.COPY', 'src', '$.old', 'missing', '$')
        env.assertEqual(replica.exists('missing'), 0)
        env.assertEqual(replica.execute_command('DUMP', 'src', NEVER_DECODE=True), payload)
        primary.execute_command('JSON.COPY', 'src', '$.old', 'replayed', '$')
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        env.assertEqual(replica.execute_command('JSON.GET', 'replayed'), '2')
    finally:
        replica.config_set('replica-read-only', original)


def test_lazy_expiration_skips_multikey_commands_and_only_deletes_object_members():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":{"0":0},"due":1}').ok()
    _expire_soon(env, 'doc', "$.a['0']", '$.due')
    env.expect('JSON.MSET', 'doc', '$.a', '[2]').ok()
    env.expect('JSON.MGET', 'doc', '$.due').equal(['[1]'])
    env.expect('JSON.GET', 'doc').equal('{"a":[2]}')


def test_replica_reads_hide_expired_members_without_sweeping():
    env = Env(decodeResponses=True)
    if not env.useSlaves or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    primary = env.getConnection()
    replica = env.getSlaveConnection()
    key = 'replica-expiry'
    hash_key = 'replica-expiry-hash'
    primary.execute_command('JSON.SET', key, '$', '{"obj":{"a.b":1,"keep":2}}')
    primary.execute_command('HSET', hash_key, 'a.b', 1, 'keep', 2)
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
    original = replica.config_get('replica-read-only')['replica-read-only']
    replica.config_set('replica-read-only', 'no')
    try:
        env.assertEqual(replica.execute_command(CMD, key, 1, 'PATHS', 1, "$.obj['a.b']"), [1])
        env.assertEqual(replica.execute_command('HPEXPIREAT', hash_key, 1, 'FIELDS', 1, 'a.b'), [1])
        payload = replica.execute_command('DUMP', key, NEVER_DECODE=True)
        for read_only in ('no', 'yes'):
            replica.config_set('replica-read-only', read_only)
            env.assertEqual(replica.execute_command('JSON.GET', key), '{"obj":{"keep":2}}')
            env.assertEqual(replica.execute_command('JSON.GET', key, "$.obj['a.b']"), '[]')
            env.assertEqual(replica.execute_command('JSON.GET', key, '$.obj.*'), '[2]')
            env.assertEqual(replica.execute_command('JSON.MGET', key, "$.obj['a.b']"), ['[]'])
            env.assertEqual(replica.execute_command('JSON.COUNT', key, "$.obj['a.b']"), 0)
            env.assertEqual(replica.execute_command('JSON.COUNT', key, '$.obj.*'), 1)
            env.assertEqual(replica.execute_command('JSON.PATH', key, "$.obj['a.b']"), '[]')
            hkeys = replica.execute_command('HKEYS', hash_key)
            hlen = replica.execute_command('HLEN', hash_key)
            env.assertEqual(hkeys, ['keep'])
            env.assertEqual(hlen, 2)
            env.assertEqual(replica.execute_command('JSON.OBJKEYS', key, '.obj'), hkeys)
            env.assertEqual(replica.execute_command('JSON.OBJLEN', key, '.obj'), hlen)
            env.assertEqual(replica.execute_command('DUMP', key, NEVER_DECODE=True), payload)
        replica.config_set('replica-read-only', 'no')
        hfe = replica.execute_command('HPEXPIREAT', hash_key, FUTURE, 'XX', 'FIELDS', 1, 'a.b')
        env.assertEqual(replica.execute_command(CMD, key, FUTURE, 'XX', 'PATHS', 1, "$.obj['a.b']"), hfe)
        env.assertEqual(replica.execute_command(CMD, key, 0, 'PATHS', 1, '$.obj'), [1])
        env.assertEqual(replica.execute_command('JSON.GET', key), '{}')
        env.assertEqual(replica.execute_command('JSON.OBJLEN', key), 1)
        env.assertEqual(replica.exists(key), 1)
        env.assertEqual(replica.execute_command(CMD, key, FUTURE, 'XX', 'PATHS', 1, '$.obj'), [-2])
        env.assertEqual(primary.execute_command('JSON.GET', key, "$.obj['a.b']"), '[1]')
        primary.execute_command('JSON.NUMINCRBY', key, "$.obj['a.b']", 3)
        primary.execute_command(CMD, key, FUTURE, 'PATHS', 2, '$.obj', "$.obj['a.b']")
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        env.assertEqual(replica.execute_command('JSON.GET', key, "$.obj['a.b']"), '[4]')
    finally:
        replica.config_set('replica-read-only', original)


def test_expiring_parent_forgets_future_descendant_deadline():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a":{"b":1},"keep":0}').ok()
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, '$.a.b').equal([1])
    _expire_soon(env, 'doc', '$.a')
    env.expect('JSON.SET', 'doc', '$.a', '{"b":2}', 'NX').ok()
    env.expect(CMD, 'doc', FUTURE, 'XX', 'PATHS', 1, '$.a.b').equal([0])


def test_partial_deadline_replication_matches_hash():
    env = _lazy_only_env()
    if not env.useSlaves or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    primary, replica = env.getConnection(), env.getSlaveConnection()

    def expire_both(conn, timestamp, flags, fields, expected):
        hfe = conn.execute_command('HPEXPIREAT', 'hash', timestamp, 'FIELDS', len(fields), *fields, *flags)
        paths = [f"$['{field}']" for field in fields]
        jpe = conn.execute_command(CMD, 'doc', timestamp, 'PATHS', len(paths), *paths, *flags)
        env.assertEqual(hfe, expected, message=f'HFE: {timestamp} {flags} {fields}')
        env.assertEqual(jpe, hfe, message=f'JPE vs HFE: {timestamp} {flags} {fields}')

    primary.execute_command('HSET', 'hash', 'a.b', 1)
    primary.execute_command('JSON.SET', 'doc', '$', '{"a.b":1}')
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
    original = replica.config_get('replica-read-only')['replica-read-only']
    replica.config_set('replica-read-only', 'no')
    try:
        replica.execute_command('HSET', 'hash', 'local', 2)
        replica.execute_command('JSON.SET', 'doc', '$.local', '2')
        expire_both(primary, FUTURE, ['NX'], ['local', 'a.b', 'a.b'], [-2, 1, 0])
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        expire_both(replica, FUTURE, ['XX'], ['a.b', 'local'], [1, 0])

        primary.execute_command('HSET', 'hash', 'local', 2)
        primary.execute_command('JSON.SET', 'doc', '$.local', '2')
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        expire_both(replica, FUTURE + 20, [], ['a.b'], [1])
        expire_both(replica, FUTURE - 20, [], ['local'], [1])
        expire_both(primary, FUTURE + 10, ['LT'], ['a.b', 'local'], [0, 1])
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        expire_both(replica, FUTURE + 12, ['GT'], ['a.b'], [0])
        expire_both(replica, FUTURE + 5, ['LT'], ['local'], [0])
    finally:
        replica.config_set('replica-read-only', original)


def test_partial_deadline_assignment_writes_only_accepted_paths_to_aof():
    from redis.connection import Connection

    env = _lazy_only_env()
    if not env.useAof or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'doc', '$', '{"a.b":1,"b":2}').ok()
    name = env.envRunner._getFileName('master', '.aof.1.incr.aof')
    with open(f'{env.logDir}/appendonlydir/{name}', 'rb') as fd:
        fd.seek(0, 2)
        env.expect(CMD, 'doc', FUTURE, 'PATHS', 4, '$.b', '$.missing', "$['a.b']", '$.b').equal([1, -2, 1, 1])
        env.expect(CMD, 'doc', FUTURE, 'NX', 'PATHS', 1, '$.b').equal([0])
        env.expect('JSON.EXPIREAT', 'doc', FUTURE // 1000 + 1, 'PATHS', 1, '$.b', 'XX').equal([1])
        deadlines = []
        for cmd, ttl in [('JSON.PEXPIRE', 60000), ('JSON.EXPIRE', 120)]:
            env.expect(cmd, 'doc', ttl, 'PATHS', 1, "$['a.b']").equal([1])
            deadlines.append(env.cmd('JSON.PEXPIRETIME', 'doc', 'PATHS', 1, "$['a.b']")[0])
        env.expect('WAITAOF', 1, 0, 5000).equal([1, 0])
        payload = fd.read()
    expected = Connection().pack_command(CMD, 'doc', FUTURE, 'PATHS', 3, '$.b', "$['a.b']", '$.b')
    env.assertContains(b''.join(expected), payload)
    expected = Connection().pack_command(CMD, 'doc', FUTURE + 1000, 'PATHS', 1, '$.b', 'XX')
    env.assertContains(b''.join(expected), payload)
    for deadline in deadlines:
        expected = Connection().pack_command(CMD, 'doc', deadline, 'PATHS', 1, "$['a.b']")
        env.assertContains(b''.join(expected), payload)
    env.assertEqual(payload.upper().count(CMD.encode()), 4)
    env.expect('DEBUG', 'LOADAOF').ok()
    env.expect('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, '$.b', "$['a.b']").equal([FUTURE + 1000, deadlines[-1]])


def test_past_deadline_replays_deletions_not_the_assignment():
    env = _lazy_only_env()
    if not env.useSlaves or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    primary, replica = env.getConnection(), env.getSlaveConnection()
    path = r"$['a.b\'c']"
    key = 'immediate'
    primary.execute_command('JSON.SET', key, '$', '''{"a.b'c":1}''')
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
    original = replica.config_get('replica-read-only')['replica-read-only']
    replica.config_set('replica-read-only', 'no')
    try:
        replica.execute_command('JSON.SET', key, '$.local', '2')
        env.assertEqual(replica.execute_command(CMD, key, FUTURE, 'PATHS', 1, path), [1])
        env.assertEqual(primary.execute_command(CMD, key, 0, 'NX', 'PATHS', 2, path, '$.local'), [2, -2])
        env.assertEqual(primary.exists(key), 0)
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        env.assertEqual(replica.execute_command('JSON.GET', key), '{"local":2}')
        env.assertEqual(replica.execute_command('JSON.OBJLEN', key), 1)
    finally:
        replica.config_set('replica-read-only', original)


def test_swept_missing_member_stays_visible_when_recreated():
    env = _lazy_only_env()
    env.skipOnVersionSmaller('8.6')
    conn = env.getClusterConnectionIfNeeded()
    env.expect('JSON.SET', 'doc', '$', '{"user":{"name":1}}').ok()
    env.expect(CMD, 'doc', FUTURE, 'PATHS', 1, '$.user.name').equal([1])
    _expire_soon(env, 'doc', '$.user', conn=conn)
    if env.useSlaves and not env.isCluster():
        env.expect('WAIT', 1, 10000).equal(1)
    env.expect('JSON.MSET', 'doc', '$', '{}').ok()
    env.expect('JSON.SET', 'doc', '$.user', '{"name":2}').ok()
    if env.useAof and not env.isCluster():
        env.expect('DEBUG', 'LOADAOF').ok()
    if env.useSlaves and not env.isCluster():
        env.expect('WAIT', 1, 10000).equal(1)
        conn = env.getSlaveConnection()
    env.assertEqual(conn.execute_command('JSON.GET', 'doc', '$.user.name'), '[2]')
    env.assertEqual(conn.execute_command('JSON.PEXPIRETIME', 'doc', 'PATHS', 2, '$.user', '$.user.name'), [-1, FUTURE])


def test_lazy_deletion_replicates_missing_members_to_writable_replica():
    env = _lazy_only_env()
    if not env.useSlaves or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    primary, replica = env.getConnection(), env.getSlaveConnection()
    key = 'expiry'
    path = r"$['a.b\'c\\d']"
    primary.execute_command('JSON.SET', key, '$', r'''{"a.b'c\\d":1,"stale":2}''')
    _expire_soon(env, key, path, '$.stale', conn=primary)
    primary.execute_command('JSON.MSET', key, '$', r'''{"a.b'c\\d":1}''')
    env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
    original = replica.config_get('replica-read-only')['replica-read-only']
    replica.config_set('replica-read-only', 'no')
    try:
        replica.execute_command('JSON.SET', key, '$.stale', '3')
        replica.execute_command('JSON.SET', key, '$.keep', '5')
        env.assertEqual(replica.execute_command(CMD, key, FUTURE, 'XX', 'PATHS', 2, path, '$.stale'), [-2, -2])
        env.assertEqual(primary.execute_command('JSON.GET', key), None)
        env.assertEqual(primary.execute_command('WAIT', 1, 10000), 1)
        env.assertEqual(replica.execute_command('JSON.GET', key), '{"keep":5}')
        replica.execute_command('JSON.SET', key, path, '4')
        env.assertEqual(replica.execute_command(CMD, key, FUTURE, 'XX', 'PATHS', 1, path), [0])
    finally:
        replica.config_set('replica-read-only', original)


def test_lazy_deletion_aof_replay_preserves_order():
    env = _lazy_only_env()
    if not env.useAof or env.isCluster():
        env.skip()
    env.skipOnVersionSmaller('8.6')
    env.expect('JSON.SET', 'gone', '$', '{"last":1}').ok()
    _expire_soon(env, 'gone', '$.last')
    env.expect('JSON.GET', 'gone').equal(None)
    env.expect('JSON.SET', 'doc', '$', '{"a.b":1,"a":{"b":2}}').ok()
    _expire_soon(env, 'doc', "$['a.b']")
    env.expect('JSON.SET', 'doc', "$['a.b']", '3', 'NX').ok()
    env.expect('DEBUG', 'LOADAOF').ok()
    env.expect('EXISTS', 'gone').equal(0)
    env.expect('JSON.MGET', 'doc', "$['a.b']").equal(['[3]'])
    env.expect('JSON.MGET', 'doc', '$.a.b').equal(['[2]'])


def test_json_pexpireat_invalid_arguments():
    env = Env(decodeResponses=True)
    for timestamp in (-1, 70368744177664, '1.5', 'not-an-integer'):
        env.expect(CMD, 'doc', timestamp, 'PATHS', 1, '$').raiseError()
    for args in ((), ('NX',), ('PATHS',), ('FIELDS', 1, '$'),
                 ('PATHS', 0, '$'), ('PATHS', -1, '$'), ('PATHS', 'x', '$'),
                 ('PATHS', 2, '$'), ('PATHS', 1, '$', '$.extra'),
                 ('PATHS', 1, '$', 'PATHS', 1, '$'), ('NX', 'XX', 'PATHS', 1, '$'),
                 ('LT', 'PATHS', 1, '$', 'GT'), ('PATHS', 2, '$', '$['),
                 ('PATHS', 1, '$.a + 1')):
        env.expect(CMD, 'doc', 0, *args).raiseError()


def test_deadline_query_and_persist_command_info():
    env = Env(decodeResponses=True)
    if server_version_is_less_than('7.0.0'):
        env.skip()
    for cmd, flag in [('JSON.EXPIRETIME', 'readonly'), ('JSON.PEXPIRETIME', 'readonly'),
                      ('JSON.TTL', 'readonly'), ('JSON.PTTL', 'readonly'), ('JSON.PERSIST', 'write')]:
        env.expect('COMMAND GETKEYS', cmd, 'doc', 'PATHS', 1, '$.a').equal(['doc'])
        info = env.cmd('COMMAND INFO ' + cmd)[0]
        env.assertEqual(info[1], -5)
        env.assertContains(flag, info[2])
        docs = _extract_docs_for_command(env.cmd('COMMAND DOCS ' + cmd), cmd.lower())
        key, paths = map(_kv_list_to_dict, docs['arguments'])
        env.assertEqual((key['type'], paths['token']), ('key', 'PATHS'))


def test_json_pexpireat_command_info():
    _check_expire_command_info(CMD, 'unix-time-milliseconds', 'unix-time')


def test_json_expireat_command_info():
    _check_expire_command_info('JSON.EXPIREAT', 'unix-time-seconds', 'unix-time')


def test_json_expire_command_info():
    _check_expire_command_info('JSON.EXPIRE', 'seconds', 'integer')


def test_json_pexpire_command_info():
    _check_expire_command_info('JSON.PEXPIRE', 'milliseconds', 'integer')


def _check_expire_command_info(cmd, time_name, time_type):
    env = Env(decodeResponses=True)
    if server_version_is_less_than('7.0.0'):
        env.skip()
    env.expect('COMMAND GETKEYS', cmd, 'doc', 0, 'PATHS', 1, '$').equal(['doc'])
    info = env.cmd('COMMAND INFO ' + cmd)[0]
    env.assertEqual(info[1], -6)
    env.assertContains('write', info[2])
    env.assertEqual(info[3:6], [1, 1, 1])
    docs = _extract_docs_for_command(env.cmd('COMMAND DOCS ' + cmd), cmd.lower())
    key, timestamp, condition, paths = map(_kv_list_to_dict, docs['arguments'])
    env.assertEqual((key['type'], timestamp['type']), ('key', time_type))
    env.assertEqual(timestamp['name'], time_name)
    env.assertContains('optional', condition['flags'])
    env.assertEqual([_kv_list_to_dict(c)['token'] for c in condition['arguments']],
                    ['NX', 'XX', 'GT', 'LT'])
    env.assertEqual(paths['token'], 'PATHS')
    count, path = map(_kv_list_to_dict, paths['arguments'])
    env.assertEqual((count['type'], path['type']), ('integer', 'string'))
    env.assertContains('multiple', path['flags'])
