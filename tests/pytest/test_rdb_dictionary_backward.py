"""RDB files written before encoding v5 load, and saving them again shares their strings (MOD-21370).

The fixtures in tests/files hold the documents of `_documents()`, saved by released servers:
`rdb_dictionary_encver3.rdb` by redis:8.6.3 (RedisJSON 8.6, JSON text) and
`rdb_dictionary_encver4.rdb` by redis:8.12.0 (RedisJSON 8.12, CBOR). To make them again, run
`python3 tests/pytest/test_rdb_dictionary_backward.py | redis-cli` against an empty server of that
image and SAVE.
"""

import json
import os
import random
import re
import shutil
import string
import struct
import sys
import time


FILES = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'files')
FIXTURES = {3: 'rdb_dictionary_encver3.rdb', 4: 'rdb_dictionary_encver4.rdb'}
LOG_MARK = 'JSON RDB dictionary'


def _documents():
    """Documents that repeat a long text, a shorter note and object keys long enough to share."""
    rng = random.Random(21370)
    text = ''.join(rng.choices(string.ascii_letters + string.digits, k=1024))
    note = ''.join(rng.choices(string.ascii_letters + string.digits, k=256))
    return {f'backward:{i}': {'shared_text_field': text,
                              'nested_object': {'shared_note_field': note, 'tags': [note[:32], i, None, True]},
                              'n': i, 'ratio': i / 4}
            for i in range(16)}


def _holds_encver(rdb, encver):
    """Whether the RDB holds a ReJSON-RL value of `encver`. Redis writes a module type id, nine
    6-bit name characters and a 10-bit encoding version, as 0x81 and 8 big-endian bytes."""
    charset = string.ascii_uppercase + string.ascii_lowercase + string.digits + '-_'
    type_id = 0
    for char in 'ReJSON-RL':
        type_id = type_id << 6 | charset.index(char)
    return b'\x81' + struct.pack('>Q', type_id << 10 | encver) in rdb


def _is_flex(env):
    return env.getConnection().config_get('bigredis-enabled').get('bigredis-enabled') == 'yes'


def _rdb_path(env):
    connection = env.getConnection()
    return os.path.join(connection.config_get('dir')['dir'], connection.config_get('dbfilename')['dbfilename'])


def _module_log(env):
    path = os.path.join(env.logDir, env.envRunner._getFileName('master', '.log'))
    with open(path, errors='replace') as log:
        return [line.strip() for line in log if LOG_MARK in line]


def _field(line, name):
    match = re.search(rf'\b{name}=(\d+)', line)
    return int(match.group(1)) if match else -1


def _log_pid(line):
    match = re.match(r'(\d+):', line)
    return match and match.group(1)


def _save(env):
    # Replica synchronization can start a background save between commands.
    deadline = time.monotonic() + 30
    while True:
        try:
            return env.cmd('SAVE')
        except Exception as error:
            if 'Background save already in progress' not in str(error) or time.monotonic() > deadline:
                raise
            time.sleep(0.01)


def _assert_documents(env, documents):
    for key, document in documents.items():
        env.assertEqual(json.loads(env.cmd('JSON.GET', key)), document, message=key)


def _load_and_save_again(env, encver):
    """Loads the fixture of `encver` in place of the server's RDB, then saves it as a v5 stream."""
    env.skipOnCluster()
    if env.useAof or env.env.endswith('existing-env') or _is_flex(env):
        # The server loads the AOF rather than the RDB, an existing server can't be restarted, and
        # Flex saves each value on its own, so it writes no stream to compare.
        env.skip()
    with open(os.path.join(FILES, FIXTURES[encver]), 'rb') as fixture:
        old = fixture.read()
    env.assertTrue(_holds_encver(old, encver), message=f'the fixture is not encoding {encver}')
    env.assertFalse(_holds_encver(old, 5))
    path = _rdb_path(env)
    try:
        start = len(_module_log(env))
    except OSError:
        # Without the log nothing shows what the load and the save did.
        env.skip()
    env.stop()
    with open(path, 'wb') as rdb:
        rdb.write(old)
    env.start()

    documents = _documents()
    env.assertEqual(env.cmd('DBSIZE'), len(documents))
    _assert_documents(env, documents)

    if env.useSlaves:
        # Redis refuses a SAVE on a replica before its first full synchronization; the master waits
        # for the replica so that the log lines of the sync come first.
        env.assertEqual(env.cmd('WAIT', 1, 30000), 1)
    saved_from = len(_module_log(env))
    env.assertTrue(_save(env))
    lines = _module_log(env)[saved_from:]
    started = [line for line in lines if 'phase=persistence_start' in line]
    env.assertTrue(started, message=f'no stream started: {lines}')
    env.assertContains('mode=stream', started[-1] if started else '')
    ended = [line for line in lines
             if 'phase=persistence_ended' in line and started and _log_pid(line) == _log_pid(started[-1])]
    env.assertTrue(ended, message=f'no stream summary: {lines}')
    # Every document after the first refers to the strings the first one defined.
    env.assertGreaterEqual(_field(ended[-1] if ended else '', 'refs'), len(documents) - 1)

    with open(path, 'rb') as rdb:
        new = rdb.read()
    env.assertTrue(_holds_encver(new, 5))
    message = f'encoding {encver} RDB {len(old)} bytes, encoding 5 RDB {len(new)} bytes'
    env.assertLess(len(new) * 4, len(old), message=message)

    # The v5 RDB loads back with every document as it was.
    env.expect('DEBUG', 'RELOAD', 'NOSAVE').ok()
    _assert_documents(env, documents)
    lines = _module_log(env)[start:]
    env.assertFalse(any('status=refused' in line for line in lines), message=str(lines))


def test_an_encoding_3_rdb_loads_and_saves_smaller_as_a_stream(env):
    _load_and_save_again(env, 3)


def test_an_encoding_4_rdb_loads_and_saves_smaller_as_a_stream(env):
    _load_and_save_again(env, 4)


if __name__ == '__main__':
    # The commands that build a fixture, for redis-cli: JSON has no single quote to escape.
    for key, document in _documents().items():
        sys.stdout.write(f"JSON.SET {key} $ '{json.dumps(document, separators=(',', ':'))}'\n")
