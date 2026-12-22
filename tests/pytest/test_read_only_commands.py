import redis
from RLTest import Env

# Every command flagged "readonly" must leave the dataset alone, with valid and invalid arguments:
# such commands run on read-only replicas and for users who hold only read permissions.

DOC = '{"a":1,"s":"str","arr":[1,2,3,"x"],"o":{"k":"v","n":{"m":[1,{"z":2}]}}}'
KEYS = ['j{k}']
WRONG_TYPE = ['str{k}']

CASES = {
    'json.arrindex': [['j{k}', '$.arr', 2], ['j{k}', '$..arr', '"x"', 0, -1]],
    'json.arrlen': [['j{k}', '$.arr'], ['j{k}', '$..m']],
    'json.count': [['j{k}', '$..*']],
    'json.debug': [['MEMORY', 'j{k}', '$'], ['MEMORY', 'j{k}'], ['HELP']],
    'json.get': [['j{k}'], ['j{k}', '$..m'], ['j{k}', 'INDENT', ' ', 'NEWLINE', '\n', 'SPACE', ' ', '$']],
    'json.mget': [['j{k}', 'missing{k}', '$.a']],
    'json.objkeys': [['j{k}', '$.o']],
    'json.objlen': [['j{k}', '$..o']],
    'json.path': [['j{k}', '$..z'], ['j{k}', '$.a', '$.missing']],
    'json.resp': [['j{k}', '$'], ['j{k}']],
    'json.strlen': [['j{k}', '$.s']],
    'json.type': [['j{k}', '$..*']],
}


def setup(con):
    con.flushall()
    con.set('str{k}', 'hello')
    con.execute_command('JSON.SET', 'j{k}', '$', DOC)


def state(con):
    # Module types have no digest callback (DEBUG DIGEST-VALUE is the same for every key), so compare DUMP.
    keys = sorted(con.keys('*'))
    return (con.info('persistence')['rdb_changes_since_last_save'], keys,
            [con.dump(k) for k in keys], [con.pttl(k) for k in keys])


def changed(before, after):
    return [part for part, b, a in zip(('dirty', 'keys', 'values', 'ttls'), before, after) if b != a]


def variants(args):
    yield 'valid', args
    for i, arg in enumerate(args):
        if arg in KEYS:
            for other in ['missing{k}'] + WRONG_TYPE:
                yield 'key', args[:i] + [other] + args[i + 1:]
        elif isinstance(arg, (int, float)):
            yield 'number', args[:i] + ['abc'] + args[i + 1:]
    yield 'extra arg', args + ['BADARG']
    if args:
        yield 'missing arg', args[:-1]


def test_read_only_commands_do_not_change_data():
    env = Env()
    env.skipOnCluster()
    con = env.getConnection()
    read_only = sorted(name for name, info in con.command().items()
                       if name.startswith('json.') and 'readonly' in info['flags'])
    env.assertTrue(len(read_only) > 0, message='no read-only commands found')
    env.assertEqual([name for name in read_only if name not in CASES], [], message='read-only command without a case')
    for name in read_only:
        for args in CASES.get(name, []):
            for kind, call in variants(args):
                setup(con)
                before = state(con)
                for _ in range(3):
                    try:
                        con.execute_command(name, *call)
                    except redis.ResponseError:
                        pass
                env.assertEqual(changed(before, state(con)), [], message=f'{name} {call} ({kind})')
