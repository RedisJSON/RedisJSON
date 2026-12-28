from redis.exceptions import ResponseError
from common import *

# The schema registry lives in each shard's memory; nothing propagates it between shards.
# CREATE/BIND/UNBIND/DEL carry request_policy:all_shards, but redis-py's cluster client does not
# act on it: it refuses JSON.SCHEMA.* unless target nodes are given, so these tests send schema
# commands to each master directly. They need an OSS cluster with >= 2 shards.

ADULT = '{"properties":{"age":{"minimum":18}}}'


def _require_shards(env, count=2):
    if not env.isCluster() or env.shardsCount < count:
        env.skip()


def _port(conn):
    return conn.connection_pool.connection_kwargs['port']


def _keys_per_shard(env, prefix='user:'):
    """The first key '<prefix><n>' owned by each master, in getOSSMasterNodesConnectionList() order."""
    cluster = env.getClusterConnectionIfNeeded()
    ports = [_port(conn) for conn in env.getOSSMasterNodesConnectionList()]
    owned, n = {}, 0
    while len(owned) < len(ports):
        key = f'{prefix}{n}'
        owned.setdefault(ports.index(cluster.get_node_from_key(key).port), key)
        n += 1
    return [owned[i] for i in range(len(ports))]


def _owner(env, key):
    cluster = env.getClusterConnectionIfNeeded()
    return cluster.get_redis_connection(cluster.get_node_from_key(key))


def _call(conn, *args):
    try:
        return conn.execute_command(*args)
    except ResponseError as e:
        return str(e)


def _registry(conn):
    """One shard's schemas as {name: (definition, bindings)}. No command compares shards, so
    finding a divergence means reading every master and comparing."""
    return {name: (conn.execute_command('JSON.SCHEMA.GET', name),
                   conn.execute_command('JSON.SCHEMA.BINDS', name))
            for name in conn.execute_command('JSON.SCHEMA.LIST')}


def _move_slot(env, slot, src, dst, keys):
    src_id = src.execute_command('CLUSTER', 'MYID')
    dst_id = dst.execute_command('CLUSTER', 'MYID')
    dst.execute_command('CLUSTER', 'SETSLOT', slot, 'IMPORTING', src_id)
    src.execute_command('CLUSTER', 'SETSLOT', slot, 'MIGRATING', dst_id)
    host = dst.connection_pool.connection_kwargs['host']
    src.execute_command('MIGRATE', host, _port(dst), '', 0, 5000, 'KEYS', *keys)
    for conn in [dst] + env.getOSSMasterNodesConnectionList():
        conn.execute_command('CLUSTER', 'SETSLOT', slot, 'NODE', dst_id)


def test_schema_cluster_broadcast_create_enforces_on_every_shard(env):
    _require_shards(env)
    cluster = env.getClusterConnectionIfNeeded()
    replies = cluster.execute_command('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:',
                                      target_nodes='primaries')
    env.assertEqual(list(replies.values()), ['OK'] * env.shardsCount, message=replies)
    for conn in env.getOSSMasterNodesConnectionList():
        env.assertEqual(conn.execute_command('JSON.SCHEMA.LIST'), ['adult'])
        env.assertEqual(conn.execute_command('JSON.SCHEMA.BINDS', 'adult'), [['user:', 'MODIFIED_ONLY']])
    for key in _keys_per_shard(env):
        env.assertContains("Schema 'adult' failed at $['age']", _call(cluster, 'JSON.SET', key, '$', '{"age":1}'))
        env.assertEqual(cluster.execute_command('EXISTS', key), 0)
        env.assertEqual(_call(cluster, 'JSON.SET', key, '$', '{"age":30}'), 'OK')
        env.assertEqual(_owner(env, key).execute_command('JSON.SCHEMA.VALIDATE', key), [])


def test_schema_cluster_registry_is_local_to_each_shard(env):
    _require_shards(env)
    masters = env.getOSSMasterNodesConnectionList()
    keys = _keys_per_shard(env)
    create = ('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:')
    env.assertEqual(masters[0].execute_command(*create), 'OK')
    env.assertContains("Schema 'adult' failed", _call(masters[0], 'JSON.SET', keys[0], '$', '{"age":1}'))
    for conn, key in zip(masters[1:], keys[1:]):
        env.assertEqual(conn.execute_command('JSON.SCHEMA.LIST'), [])
        env.assertEqual(_call(conn, 'JSON.SET', key, '$', '{"age":1}'), 'OK')

    # A retried broadcast is not idempotent: the shard that already has the schema refuses it.
    replies = [_call(conn, *create) for conn in masters]
    env.assertContains('Schema already exists', replies[0])
    env.assertEqual(replies[1:], ['OK'] * (len(masters) - 1))

    # Documents written while a shard had no schema stay; VALIDATE reports them.
    for conn, key in zip(masters[1:], keys[1:]):
        violations = conn.execute_command('JSON.SCHEMA.VALIDATE', key)
        env.assertEqual([v[0] for v in violations], ['adult'], message=violations)


def test_schema_cluster_bind_unbind_del_broadcast(env):
    _require_shards(env)
    masters = env.getOSSMasterNodesConnectionList()
    cluster = env.getClusterConnectionIfNeeded()
    keys = _keys_per_shard(env, 'acct:')
    env.broadcast('JSON.SCHEMA.CREATE', 'adult', ADULT)
    env.broadcast('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'acct:', 'POLICY', 'ALWAYS')
    for conn in masters:
        env.assertEqual(conn.execute_command('JSON.SCHEMA.BINDS', 'adult'), [['acct:', 'ALWAYS']])
    for key in keys:
        env.assertContains("Schema 'adult' failed", _call(cluster, 'JSON.SET', key, '$', '{"age":1}'))

    env.broadcast('JSON.SCHEMA.UNBIND', 'adult', 'PREFIX', 1, 'acct:')
    for conn in masters:
        env.assertEqual(conn.execute_command('JSON.SCHEMA.BINDS', 'adult'), [])
    for key in keys:
        env.assertEqual(_call(cluster, 'JSON.SET', key, '$', '{"age":1}'), 'OK')

    env.broadcast('JSON.SCHEMA.DEL', 'adult')
    for conn in masters:
        env.assertEqual(conn.execute_command('JSON.SCHEMA.LIST'), [])


def test_schema_cluster_same_name_can_differ_between_shards(env):
    # Nothing checks that shards agree: one name can hold a different definition and policy
    # on each shard, and the same write then passes on one shard and fails on another.
    _require_shards(env)
    masters = env.getOSSMasterNodesConnectionList()
    keys = _keys_per_shard(env)
    min18, min21 = '{"properties":{"age":{"minimum":18}}}', '{"properties":{"age":{"minimum":21}}}'
    masters[0].execute_command('JSON.SCHEMA.CREATE', 'adult', min18, 'PREFIX', 1, 'user:')
    masters[1].execute_command('JSON.SCHEMA.CREATE', 'adult', min21, 'PREFIX', 1, 'user:', 'POLICY', 'ALWAYS')

    env.assertEqual(_call(masters[0], 'JSON.SET', keys[0], '$', '{"age":20}'), 'OK')
    env.assertContains('20 is less than the minimum of 21', _call(masters[1], 'JSON.SET', keys[1], '$', '{"age":20}'))
    env.assertEqual(_registry(masters[0]), {'adult': (min18, [['user:', 'MODIFIED_ONLY']])})
    env.assertEqual(_registry(masters[1]), {'adult': (min21, [['user:', 'ALWAYS']])})
    for conn in masters[2:]:
        env.assertEqual(_registry(conn), {})


def test_schema_cluster_partial_fan_out_leaves_shards_diverged(env):
    # A BIND that reached one shard and a DEL that reached another leave three registry states.
    _require_shards(env)
    masters = env.getOSSMasterNodesConnectionList()
    keys = _keys_per_shard(env)
    env.broadcast('JSON.SCHEMA.CREATE', 'adult', ADULT)
    masters[0].execute_command('JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'user:')
    masters[1].execute_command('JSON.SCHEMA.DEL', 'adult')

    env.assertEqual(_registry(masters[0]), {'adult': (ADULT, [['user:', 'MODIFIED_ONLY']])})
    env.assertEqual(_registry(masters[1]), {})
    for conn in masters[2:]:
        env.assertEqual(_registry(conn), {'adult': (ADULT, [])})
    env.assertContains("Schema 'adult' failed", _call(masters[0], 'JSON.SET', keys[0], '$', '{"age":1}'))
    for conn, key in zip(masters[1:], keys[1:]):
        env.assertEqual(_call(conn, 'JSON.SET', key, '$', '{"age":1}'), 'OK')

    # Unlike CREATE, a retried BIND succeeds where it already applied; it fails only where
    # the schema is gone, so that shard needs CREATE again.
    replies = [_call(conn, 'JSON.SCHEMA.BIND', 'adult', 'PREFIX', 1, 'user:') for conn in masters]
    env.assertContains('Schema not found', replies[1])
    env.assertEqual(replies[:1] + replies[2:], ['OK'] * (len(masters) - 1))
    env.assertEqual(masters[1].execute_command('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:'), 'OK')
    env.assertEqual([_registry(conn) for conn in masters], [_registry(masters[0])] * len(masters))


def test_schema_cluster_copy_destination_in_one_slot(env):
    _require_shards(env)
    env.broadcast('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:')
    cluster = env.getClusterConnectionIfNeeded()
    env.assertEqual(_call(cluster, 'JSON.SET', 'src:{t}', '$', '{"age":1}'), 'OK')

    env.assertContains('hash to the same slot', _call(_owner(env, 'src:{t}'), 'JSON.COPY', 'src:{t}', '$', 'user:{other}', '$'))

    env.assertContains("Schema 'adult' failed", _call(cluster, 'JSON.COPY', 'src:{t}', '$', 'user:{t}', '$'))
    env.assertEqual(cluster.execute_command('EXISTS', 'user:{t}'), 0)
    env.assertEqual(_call(cluster, 'JSON.SET', 'src:{t}', '$.age', '30'), 'OK')
    env.assertTrue(cluster.execute_command('JSON.COPY', 'src:{t}', '$', 'user:{t}', '$'))
    env.assertEqual(cluster.execute_command('JSON.GET', 'user:{t}'), '{"age":30}')


def test_schema_cluster_slot_migration_moves_documents_as_is(env):
    _require_shards(env)
    masters = env.getOSSMasterNodesConnectionList()
    src, dst = masters[0], masters[1]
    key = _keys_per_shard(env)[0]
    slot = src.execute_command('CLUSTER', 'KEYSLOT', key)

    # Only the destination has the schema, so the source accepts an invalid document.
    dst.execute_command('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:')
    env.assertEqual(_call(src, 'JSON.SET', key, '$', '{"age":1,"name":"a"}'), 'OK')
    _move_slot(env, slot, src, dst, [key])

    # MIGRATE lands through RESTORE, which does not validate: the document arrives unchanged.
    env.assertEqual(dst.execute_command('JSON.GET', key), '{"age":1,"name":"a"}')
    env.assertEqual([v[0] for v in dst.execute_command('JSON.SCHEMA.VALIDATE', key)], ['adult'])

    # The new owner enforces the default MODIFIED_ONLY policy on later writes.
    env.assertEqual(_call(dst, 'JSON.SET', key, '$.name', '"b"'), 'OK')
    env.assertContains("Schema 'adult' failed at $['age']", _call(dst, 'JSON.SET', key, '$.age', '2'))
    env.assertEqual(_call(dst, 'JSON.SET', key, '$.age', '20'), 'OK')
    env.assertEqual(dst.execute_command('JSON.SCHEMA.VALIDATE', key), [])
    env.assertContains(f':{_port(dst)}', _call(src, 'JSON.SET', key, '$.age', '1'))  # MOVED to dst


def test_schema_cluster_added_shard_starts_without_schemas(env):
    _require_shards(env)
    env.broadcast('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:')
    src = env.getOSSMasterNodesConnectionList()[0]
    key = _keys_per_shard(env)[0]
    slot = src.execute_command('CLUSTER', 'KEYSLOT', key)

    env.addShardToClusterIfExists()
    new = env.getOSSMasterNodesConnectionList()[-1]
    env.assertEqual(new.execute_command('JSON.SCHEMA.LIST'), [])
    env.assertEqual(_call(src, 'JSON.SET', key, '$', '{"age":30}'), 'OK')
    _move_slot(env, slot, src, new, [key])

    # Until the operator creates the schema on the new shard, its keys are not enforced.
    env.assertEqual(_call(new, 'JSON.SET', key, '$.age', '1'), 'OK')
    new.execute_command('JSON.SCHEMA.CREATE', 'adult', ADULT, 'PREFIX', 1, 'user:')
    env.assertContains("Schema 'adult' failed", _call(new, 'JSON.SET', key, '$.age', '2'))
