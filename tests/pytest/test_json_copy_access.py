from test_json_copy import copy_response
import json
from unittest import TestCase

from redis.exceptions import ClusterCrossSlotError
from common import skip_redis_less_than


@skip_redis_less_than(redis_less_than='7.0')
def test_json_copy_requires_source_read_and_destination_write(env):
    env.skipOnCluster()  # Authentication below is scoped to one standalone connection.
    admin = env.getConnection()
    source, destination = 'copy:source', 'copy:destination'
    admin.execute_command('JSON.SET', source, '$', '{"value":{"city":"Haifa"}}')
    admin.execute_command('JSON.SET', destination, '$', '{"target":"keep"}')
    before_source = admin.execute_command('JSON.GET', source)
    before_destination = admin.execute_command('JSON.GET', destination)
    username = 'copy_access_test'
    try:
        # Lack of either permission must reject the command, even with a condition
        # that would otherwise skip it. WRITE permission does not imply READ.
        for patterns in [
            ['%W~' + destination],
            ['%W~' + source, '%W~' + destination],
            ['%R~' + source],
            ['%R~' + source, '%R~' + destination],
        ]:
            admin.execute_command('ACL', 'SETUSER', username, 'reset', 'on',
                                  '>copy-password', '+json.copy', *patterns)
            env.expect('AUTH', username, 'copy-password').true()
            for condition in [[], ['NX'], ['XX']]:
                env.expect('JSON.COPY', source, '$.value', destination, '$.target',
                           *condition).raiseError().contains('permissions')
            env.assertEqual(admin.execute_command('JSON.GET', source), before_source)
            env.assertEqual(admin.execute_command('JSON.GET', destination), before_destination)

        admin.execute_command('ACL', 'SETUSER', username, 'reset', 'on', '>copy-password',
                              '+json.copy', '%R~' + source, '%W~' + destination)
        env.expect('AUTH', username, 'copy-password').true()
        env.expect('JSON.COPY', source, '$.value', destination, '$.target').equal(copy_response(env, [["$['target']", '{"city":"Haifa"}']]))
        env.assertEqual(json.loads(admin.execute_command('JSON.GET', destination)),
                        {'target': {'city': 'Haifa'}})
        # The copy grant does not grant direct reads of the destination or writes
        # to the source, nor access to other commands.
        env.expect('JSON.GET', destination).raiseError().contains('permissions')
        env.expect('JSON.COPY', destination, '$', source, '$').raiseError().contains('permissions')
        env.assertEqual(admin.execute_command('JSON.GET', source), before_source)

        # Key permissions alone are insufficient without command permission.
        admin.execute_command('ACL', 'SETUSER', username, 'reset', 'on', '>copy-password',
                              '+@read', '~*')
        env.expect('AUTH', username, 'copy-password').true()
        env.expect('JSON.COPY', source, '$', destination, '$').raiseError().contains('permissions')
    finally:
        env.cmd('AUTH', 'default', '')
        admin.execute_command('ACL', 'DELUSER', username)
        admin.close()


@skip_redis_less_than(redis_less_than='7.0')
def test_json_copy_same_key_requires_both_permissions(env):
    env.skipOnCluster()
    admin = env.getConnection()
    key, username = 'copy:same', 'copy_same_access_test'
    admin.execute_command('JSON.SET', key, '$', '{"source":42}')
    try:
        for pattern in ['%R~' + key, '%W~' + key]:
            admin.execute_command('ACL', 'SETUSER', username, 'reset', 'on',
                                  '>copy-password', '+json.copy', pattern)
            env.expect('AUTH', username, 'copy-password').true()
            env.expect('JSON.COPY', key, '$.source', key, '$.target').raiseError().contains('permissions')
            # Same-location no-ops still need both permissions.
            env.expect('JSON.COPY', key, '$.source', key, '$.source').raiseError().contains('permissions')
        env.assertEqual(json.loads(admin.execute_command('JSON.GET', key)), {'source': 42})
        admin.execute_command('ACL', 'SETUSER', username, 'reset', 'on', '>copy-password',
                              '+json.copy', '%R~' + key, '%W~' + key)
        env.expect('AUTH', username, 'copy-password').true()
        env.expect('JSON.COPY', key, '$.source', key, '$.target').equal(copy_response(env, [["$['target']", '42']]))
        env.assertEqual(json.loads(admin.execute_command('JSON.GET', key)),
                        {'source': 42, 'target': 42})
    finally:
        env.cmd('AUTH', 'default', '')
        admin.execute_command('ACL', 'DELUSER', username)
        admin.close()


def test_json_copy_cluster_same_slot(env):
    if not env.isCluster():
        env.skip()
    source, destination = 'source:{copy}', 'destination:{copy}'
    node = env.getConnectionByKey(source, 'GET')
    node.execute_command('JSON.SET', source, '$', '{"value":{"city":"Haifa"}}')
    node.execute_command('DEL', destination)
    env.assertEqual(node.execute_command('CLUSTER', 'KEYSLOT', source),
                    node.execute_command('CLUSTER', 'KEYSLOT', destination))
    env.assertEqual(node.execute_command('JSON.COPY', source, '$.value', destination, '$', 'NX'), copy_response(env, [['$', '{"city":"Haifa"}']]))
    env.assertEqual(json.loads(node.execute_command('JSON.GET', destination)), {'city': 'Haifa'})
    env.assertEqual(node.execute_command('JSON.COPY', source, '$.value', destination, '$', 'NX'), copy_response(env, []))
    node.execute_command('JSON.SET', source, '$.value.city', '"Paris"')
    env.assertEqual(node.execute_command('JSON.COPY', source, '$.value', destination, '$', 'XX'), copy_response(env, [['$', '{"city":"Paris"}']]))
    env.assertEqual(json.loads(node.execute_command('JSON.GET', destination)), {'city': 'Paris'})
    env.assertEqual(node.execute_command('JSON.COPY', destination, '$.city', destination, '$.backup'), copy_response(env, [["$['backup']", '"Paris"']]))
    env.assertEqual(json.loads(node.execute_command('JSON.GET', destination)),
                    {'city': 'Paris', 'backup': 'Paris'})


def test_json_copy_cluster_rejects_cross_slot(env):
    if not env.isCluster():
        env.skip()
    source = 'source:{copy}'
    primary = env.getConnectionByKey(source, 'GET')
    source_slot = primary.execute_command('CLUSTER', 'KEYSLOT', source)
    source_node = primary.execute_command('CLUSTER', 'MYID')
    # Cover different slots on the same node as well as across nodes: slot
    # equality, rather than node equality, is the command's requirement.
    targets = {}
    for i in range(100):
        key = 'destination:{copy-%d}' % i
        if primary.execute_command('CLUSTER', 'KEYSLOT', key) == source_slot:
            continue
        node = env.getConnectionByKey(key, 'GET')
        same_node = node.execute_command('CLUSTER', 'MYID') == source_node
        targets.setdefault(same_node, (key, node))
        if len(targets) == 2:
            break
    env.assertTrue(True in targets, message='no different slot on source node found')
    if len(env.getOSSMasterNodesConnectionList()) > 1:
        env.assertTrue(False in targets, message='no different-node slot found')
    primary.execute_command('JSON.SET', source, '$', '{"value":42}')
    for destination, node in targets.values():
        node.execute_command('JSON.SET', destination, '$', '{"keep":1}')
        for condition in [[], ['NX'], ['XX']]:
            # Use a direct node connection so Redis, not redis-py, rejects the request.
            with TestCase().assertRaises(ClusterCrossSlotError):
                primary.execute_command('JSON.COPY', source, '$.value', destination, '$', *condition)
        env.assertEqual(json.loads(node.execute_command('JSON.GET', destination)), {'keep': 1})
        node.execute_command('DEL', destination)
        with TestCase().assertRaises(ClusterCrossSlotError):
            primary.execute_command('JSON.COPY', source, '$.value', destination, '$', 'NX')
        env.assertEqual(node.execute_command('EXISTS', destination), 0)
    env.assertEqual(json.loads(primary.execute_command('JSON.GET', source)), {'value': 42})
