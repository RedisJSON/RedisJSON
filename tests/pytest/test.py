# -*- coding: utf-8 -*-

from functools import reduce
import random
import struct
import sys
import os
import redis
import json

import time
from RLTest import Env
from includes import *
from redis.client import NEVER_DECODE
from RLTest import Defaults

Defaults.decode_responses = True

# ----------------------------------------------------------------------------------------------

# Path to JSON test case files
HERE = os.path.abspath(os.path.dirname(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "../.."))
TESTS_ROOT = os.path.abspath(os.path.join(HERE, ".."))
JSON_PATH = os.path.join(TESTS_ROOT, 'files')

# ----------------------------------------------------------------------------------------------

# TODO: these are currently not supported so ignore them
json_ignore = [
    'pass-json-parser-0002.json',   # UTF-8 to Unicode
    'pass-json-parser-0005.json',   # big numbers
    'pass-json-parser-0006.json',   # UTF-8 to Unicode
    'pass-json-parser-0007.json',   # UTF-8 to Unicode
    'pass-json-parser-0012.json',   # UTF-8 to Unicode
    'pass-jsonsl-1.json',           # big numbers
]

# Some basic documents to use in the tests
docs = {
    'simple': {
        'foo': 'bar',
    },
    'basic': {
        'string': 'string value',
        'none': None,
        'bool': True,
        'int': 42,
        'num': 4.2,
        'arr': [42, None, -1.2, False, ['sub', 'array'], {'subdict': True}],
        'dict': {
            'a': 1,
            'b': '2',
            'c': None,
        }
    },
    'scalars': {
        'unicode': 'string value',
        'NoneType': None,
        'bool': True,
        'int': 42,
        'float': -1.2,
    },
    'values': {
        'str': 'string value',
        'NoneType': None,
        'bool': True,
        'int': 42,
        'float': -1.2,
        'dict': {},
        'list': []
    },
    'types': {
        'null':     None,
        'boolean':  False,
        'integer':  42,
        'number':   1.2,
        'string':   'str',
        'object':   {},
        'array':    [],
    },
}

#----------------------------------------------------------------------------------------------

# def getCacheInfo(env):
#     r = env
#     res = r.cmd('JSON._CACHEINFO')
#     ret = {}
#     for x in range(0, len(res), 2):
#         ret[res[x]] = res[x+1]
#     return ret


def assertOk(r, x, msg=None):
    r.assertOk(x, message=msg)

def assertExists(r, key, msg=None):
    r.assertTrue(r.exists(key), message=msg)

def assertNotExists(r, key, msg=None):
    r.assertFalse(r.exists(key), message=msg)

#----------------------------------------------------------------------------------------------

def testSetRootWithInvalidJSONValuesShouldFail(env):
    """Test that setting the root of a ReJSON key with invalid JSON values fails"""
    r = env
    invalid = ['{', '}', '[', ']', '{]', '[}', '\\', '\\\\', '',
               ' ', '\\"', '\'', '\[', '\x00', '\x0a', '\x0c',
               # '\xff' TODO pending https://github.com/RedisLabsModules/redismodule-rs/pull/15
               ]
    for i in invalid:
        r.expect('JSON.SET', 'test', '.', i).raiseError()
        assertNotExists(r, 'test%s' % i)

def testSetInvalidPathShouldFail(env):
    """Test that invalid paths fail"""
    r = env

    invalid = ['', ' ', '\x00', '\x0a', '\x0c',
               # '\xff' TODO pending https://github.com/RedisLabsModules/redismodule-rs/pull/15
               '."', '.\x00', '.\x0a\x0c', '.-foo', '.43',
               '.foo\n.bar']
    for i in invalid:
        r.expect('JSON.SET', 'test', i, 'null').raiseError()
        assertNotExists(r, 'test%s' % i)

def testSetRootWithJSONValuesShouldSucceed(env):
    """Test that the root of a JSON key can be set with any valid JSON"""
    r = env
    for v in ['string', 1, -2, 3.14, None, True, False, [], {}]:
        r.cmd('DEL', 'test')
        j = json.dumps(v)
        r.assertOk(r.execute_command('JSON.SET', 'test', '.', j))
        r.assertExists('test')
        s = json.loads(r.execute_command('JSON.GET', 'test'))
        r.assertEqual(v, s)

def testSetAddNewImmediateChild(env):

    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '$', json.dumps(docs)))
    # Make sure children are initially missing
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$.basic.dict.new_child_1'), '[]')
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$.basic.dict.new_child_2'), '[]')
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$.basic.dict.new_child_3'), '[]')
    # Add a new child (immediately/directly under an existing element)
    r.assertOk(r.execute_command('JSON.SET', 'test', '$.basic.dict.new_child_1', '"new_child_1_val"'))
    # Make sure child was added
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$.basic.dict.new_child_1'), '["new_child_1_val"]')

    # Add a new child as none-existing (immediately/directly under an existing element)
    r.assertOk(r.execute_command('JSON.SET', 'test', '$.basic.dict.new_child_2', '"new_child_2_val"', 'NX'))
    # Make sure child was added
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$.basic.dict.new_child_2'), '["new_child_2_val"]')

    # Do not add a new child as already-existing (immediately/directly under an existing element)
    r.assertIsNone(r.execute_command('JSON.SET', 'test', '$.basic.dict.new_child_3', '"new_child_2_val"', 'XX'))

    # Do not add a new none-direct/none-immediate child
    r.assertIsNone(r.execute_command('JSON.SET', 'test', '$.basic.dict.new_child_3.new_grandchild_1', '"new_grandchild_3_val"'))

def testSetReplaceRootShouldSucceed(env):
    """Test replacing the root of an existing key with a valid object succeeds"""
    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', json.dumps(docs['basic'])))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', json.dumps(docs['simple'])))
    raw = r.execute_command('JSON.GET', 'test', '.')
    r.assertEqual(json.loads(raw), docs['simple'])
    for k, v in iter(docs['values'].items()):
        r.assertOk(r.execute_command('JSON.SET', 'test', '.', json.dumps(v)))
        data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
        r.assertEqual(str(type(data)), '<class \'{}\'>'.format(k))
        r.assertEqual(data, v)

def testSetGetWholeBasicDocumentShouldBeEqual(env):
    """Test basic JSON.GET/JSON.SET"""
    r = env
    data = json.dumps(docs['basic'])
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', data))
    r.assertExists('test')
    r.assertEqual(json.dumps(json.loads(r.execute_command('JSON.GET', 'test'))), data)

def testCompactRootGetReplyBytes(env):
    for doc in ('null', 'true', '[]', '{}', '[1,256,-2]', '[18446744073709551615]',
                r'"0123456789abcdef\ntrailing"', r'{"s":"a\"b\n","n":1.5}'):
        env.expect('JSON.SET', 'root', '$', doc).ok()
        env.expect('JSON.GET', 'root').equal(doc)
        env.expect('JSON.GET', 'root', '.').equal(doc)
        env.expect('JSON.GET', 'root', '$').equal('[' + doc + ']')

    env.expect('JSON.GET', 'root', 'SPACE', ' ', '$').equal(r'[{"s": "a\"b\n","n": 1.5}]')
    env.expect('JSON.GET', 'root', '$.missing').equal('[]')
    env.expect('JSON.GET', 'root', '$.n').equal('[1.5]')

    env.expect('JSON.SET', 'root', '$', '[1.5,-2.25,3.0]', 'FPHA', 'FP16').ok()
    env.expect('JSON.GET', 'root', '$').equal('[[1.5,-2.25,3.0]]')


def testSetBehaviorModifyingSubcommands(env):
    """Test JSON.SET's NX and XX subcommands"""
    r = env

    # test against the root
    r.assertIsNone(r.execute_command('JSON.SET', 'test', '.', '{}', 'XX'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{}', 'NX'))
    r.assertIsNone(r.execute_command('JSON.SET', 'test', '.', '{}', 'NX'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{}', 'XX'))

    # test an object key
    r.assertIsNone(r.execute_command('JSON.SET', 'test', '.foo', '[]', 'XX'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.foo', '[]', 'NX'))
    r.assertIsNone(r.execute_command('JSON.SET', 'test', '.foo', '[]', 'NX'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.foo', '[1]', 'XX'))

    # verify failure for arrays
    r.expect('JSON.SET', 'test', '.foo[1]', 'null', 'NX').raiseError()
    # r.expect('JSON.SET', 'test', '.foo[1]', 'null', 'XX').raiseError()

    # Wrong arguments
    r.expect('JSON.SET', 'test', '.foo', '[]', '').raiseError()
    r.expect('JSON.SET', 'test', '.foo', '[]', 'NN').raiseError()
    r.expect('JSON.SET', 'test', '.foo', '[]', 'FORMAT', 'TT').raiseError()
    r.expect('JSON.SET', 'test', '.foo', '[]', 'XX', 'FORMAT', '').raiseError()
    r.expect('JSON.SET', 'test', '.foo', '[]', 'XX', 'XN').raiseError()
    r.expect('JSON.SET', 'test', '.foo', '[]', 'XX', '').raiseError()

def testSetWithBracketNotation(env):
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'x', '.', '{}'))
    r.assertOk(r.execute_command('JSON.SET', 'x', '.["f1"]', '{}'))  # Simple bracket notation
    r.assertOk(r.execute_command('JSON.SET', 'x', '.["f1"].f2', '[0,0,0]'))  # Mixed with dot notation
    r.assertOk(r.execute_command('JSON.SET', 'x', '.["f1"].f2[1]', '{}'))  # Replace in array
    r.assertOk(r.execute_command('JSON.SET', 'x', '.["f1"].f2[1]["f.]$.f"]', '{}'))  # Dots and invalid chars in the brackets
    r.assertOk(r.execute_command('JSON.SET', 'x', '.["f1"]["f2"][1]["f.]$.f"]', '1'))  # Replace existing value
    r.assertIsNone(r.execute_command('JSON.SET', 'x', '.["f3"].f2', '1'))  # Fail trying to set f2 when f3 doesn't exist
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x')), {'f1': {'f2': [0, {'f.]$.f': 1}, 0]}})  # Make sure it worked

def testGetWithBracketNotation(env):
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'x', '.', '[1,2,3]'))
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '.[1]')), 2) # dot notation - single value
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '[1]')), 2) # implicit dot notation - single value
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$.[1]')), [2]) # dollar notation - array
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$[1]')), [2]) # dollar notation - array

def testSetGetWithSpecialKey(env):
    """ Test JSON.GET/JSON.SET with special keys also with legacy syntax """
    r = env

    doc = {
        "$": "$",
        "a": "a",
        "$a": "$a",
        "$a[": "$a["
    }

    # Set doc using individual keys using legacy syntax (with implicit `$` root)
    r.assertOk(r.execute_command('JSON.SET', 'x', '$', '{"$":"$"}'))
    r.assertOk(r.execute_command('JSON.SET', 'x', 'a', '"a"'))
    r.assertOk(r.execute_command('JSON.SET', 'x', '$a', '"$a"'))
    r.assertOk(r.execute_command('JSON.SET', 'x', '$["$a["]', '"$a["'))
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$')), [doc])
    # Set doc using individual keys using legacy syntax (with explicit `.` root)
    r.assertOk(r.execute_command('JSON.SET', 'x', '.a', '"a"'))
    r.assertOk(r.execute_command('JSON.SET', 'x', '.$a', '"$a"'))
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$')), [doc])

    # Get key "$"
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$.$')), ["$"])         # dot notation
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$["$"]')), ["$"])      # bracket notation
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$')), [doc])
    # Get key "a"
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$.a')), ["a"])         # dot notation
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$["a"]')), ["a"])      # bracket notation
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', 'a')), "a")             # legacy
    # Get key "$a"
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$.$a')), ["$a"])       # dot notation
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$["$a"]')), ["$a"])    # bracket notation
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$a')), "$a")           # legacy
    # Get key "$a["
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'x', '$["$a["]')), ["$a["])  # bracket notation (cannot use dot notation)


def testSetWithPathErrors(env):
    r = env

    r.expect('JSON.SET', 'x', '.', '{}').ok()

    # Add to non static path
    r.expect('JSON.SET', 'x', '$..f', 1).raiseError()
    # r.assertEqual(str(e.exception), 'Err: wrong static path')

    # Treat object as array
    r.expect('JSON.SET', 'x', '$[0]', 1).raiseError()
    # r.assertEqual(str(e.exception), 'Err: path not an object')

def testGetWithPathErrors(env):
    r = env

    r.expect('JSON.SET', 'x', '.', '{}').ok()

    # None-existing paths are reported with an error message
    # If paths contain illegal characters, the error message must not contain them

    # Path (and error message) with embedded nulls in path
    r.expect('JSON.GET', 'x', 'gar\x00\x00bage').raiseError().contains("expected one of the following")

    # Path (and error message) with end of line delimiters
    r.expect('JSON.GET', 'x', 'not\x0d\x0aallowed by protocol').raiseError()

def testGetNonExistantPathsFromBasicDocumentShouldFail(env):
    """Test failure of getting non-existing values"""

    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test', '.', json.dumps(docs['scalars'])))

    # Paths that do not exist
    paths = ['.foo', 'boo', '.key1[0]', '.key2.bar', '.key5[99]', '.key5["moo"]']
    for p in paths:
        r.expect('JSON.GET', 'test', p).raiseError()
    # TODO uncomment
    # # Test failure in multi-path get
    #     r.expect('JSON.GET', 'test', '.bool', paths[0]).raiseError()

def testGetPartsOfValuesDocumentOneByOne(env):
    """Test type and value returned by JSON.GET"""
    r = env
    r.expect('JSON.SET', 'test', '.', json.dumps(docs['values'])).ok()
    for k, v in iter(docs['values'].items()):
        data = json.loads(r.execute_command('JSON.GET', 'test', '.{}'.format(k)))
        r.assertEqual(str(type(data)), '<class \'{}\'>'.format(k), message=k)
        r.assertEqual(data, v, message=k)

def testGetPartsOfValuesDocumentMultiple(env):
    """Test correctness of an object returned by JSON.GET"""
    r = env
    r.expect('JSON.SET', 'test', '.', json.dumps(docs['values'])).ok()
    data = json.loads(r.execute_command('JSON.GET', 'test', *docs['values'].keys()))
    r.assertEqual(data, docs['values'])

def testGetFormatting(env):
    r = env

    objects_to_test = [
        {'obj': {'f': 'v'}},
        {'arr': [0, 1]}
    ]
    formatted_objects = [
        '{{{newline}{indent}"obj":{space}{{{newline}{indent}{indent}"f":{space}"v"{newline}{indent}}}{newline}}}',
        '{{{newline}{indent}"arr":{space}[{newline}{indent}{indent}0,{newline}{indent}{indent}1{newline}{indent}]{newline}}}'
    ]

    for o in objects_to_test:
        r.assertOk(r.execute_command('JSON.SET', list(o.keys()).pop(), '$', json.dumps(o)))

    for space in ['', ' ', '\t', '  ']:
        for indent in ['', ' ', '\t', '  ']:
            for newline in ['', '\n', '\r\n']:
                for o, f in zip(objects_to_test, formatted_objects):
                    res = r.execute_command('JSON.GET', list(o.keys()).pop(), 'INDENT', indent, 'NEWLINE', newline, 'SPACE', space)
                    r.assertEqual(res, f.format(newline=newline, space=space, indent=indent))

def testBackwardRDB(env):
    env.skipOnCluster()
    if env.useAof:
        env.skip()
    dbFileName = env.cmd('config', 'get', 'dbfilename')[1]
    dbDir = env.cmd('config', 'get', 'dir')[1]
    rdbFilePath = os.path.join(dbDir, dbFileName)
    env.stop()
    try:
        os.unlink(rdbFilePath)
    except OSError:
        pass
    filePath = os.path.join(JSON_PATH, 'backward.rdb')
    os.symlink(filePath, rdbFilePath)
    env.start()

    r = env
    res = r.execute_command('JSON.GET', 'complex')
    r.assertEqual(json.loads(res), {"a":{"b":[{"c":{"d":[1,'2'],"e":None}},True],"a":'a'},"b":1,"c":True,"d":None})

    env.execute_command('DEBUG', 'RELOAD')

    res = r.execute_command('JSON.GET', 'complex')
    r.assertEqual(json.loads(res), {"a":{"b":[{"c":{"d":[1,'2'],"e":None}},True],"a":'a'},"b":1,"c":True,"d":None})

RDB_TYPE_MODULE_2 = 7
RDB_MODULE_OPCODE_EOF = 0
RDB_MODULE_OPCODE_UINT = 2
RDB_MODULE_OPCODE_STRING = 5
# NodeType discriminant from redis_json/src/backward.rs
NODETYPE_NULL = 0x1
NODETYPE_ARRAY = 0x40


def _rdb_save_len(n):
    """Encode an integer the way Redis' rdbSaveLen does."""
    if n < (1 << 6):
        return bytes([n])
    elif n < (1 << 14):
        return bytes([0x40 | (n >> 8), n & 0xFF])
    elif n <= 0xFFFFFFFF:
        return bytes([0x80]) + struct.pack('>I', n)
    else:
        return bytes([0x81]) + struct.pack('>Q', n)


def _rdb_load_len(buf, off):
    """Decode an rdbSaveLen-encoded integer; returns (value, next_offset)."""
    b = buf[off]
    kind = (b & 0xC0) >> 6
    if kind == 0:
        return b & 0x3F, off + 1
    elif kind == 1:
        return ((b & 0x3F) << 8) | buf[off + 1], off + 2
    elif b == 0x80:
        return struct.unpack('>I', buf[off + 1:off + 5])[0], off + 5
    elif b == 0x81:
        return struct.unpack('>Q', buf[off + 1:off + 9])[0], off + 9
    raise ValueError("unexpected rdb length encoding: 0x%02x" % b)


def _build_crc64_jones_table():
    """Table for Redis' CRC-64/Jones (poly 0xad93d23594c935a9, reflected in/out, init 0)."""
    reflected_poly = 0
    for i in range(64):
        if (0xad93d23594c935a9 >> i) & 1:
            reflected_poly |= 1 << (63 - i)
    table = []
    for n in range(256):
        crc = n
        for _ in range(8):
            crc = (crc >> 1) ^ reflected_poly if (crc & 1) else (crc >> 1)
        table.append(crc & 0xFFFFFFFFFFFFFFFF)
    return table


_CRC64_JONES_TABLE = _build_crc64_jones_table()


def _crc64_jones(data):
    """Table-driven CRC-64/Jones; fast enough for the multi-MB boundary payloads below."""
    crc = 0
    for byte in data:
        crc = _CRC64_JONES_TABLE[(crc ^ byte) & 0xFF] ^ (crc >> 8)
    return crc & 0xFFFFFFFFFFFFFFFF


# Sanity-check the CRC implementation against the known CRC-64/Jones check value so a wrong
# checksum never silently turns into "RESTORE failed for the wrong reason".
assert _crc64_jones(b"123456789") == 0xe9c6d914c4b8d9ca


def _build_legacy_restore_payload(genuine_dump, node_discriminant, length):
    """Forge a truncated DUMP payload that drives the legacy encver=0 loader with `length`."""
    assert genuine_dump[0] == RDB_TYPE_MODULE_2, \
        "expected RDB_TYPE_MODULE_2, got 0x%02x" % genuine_dump[0]
    module_id, _ = _rdb_load_len(genuine_dump, 1)
    # Clear the low 10 bits -> encver=0 -> backward::json_rdb_load path.
    module_id_encver0 = module_id & 0xFFFFFFFFFFFFFC00
    rdb_version = genuine_dump[-10:-8]  # reuse the running server's RDB version footer

    body = (_rdb_save_len(RDB_MODULE_OPCODE_UINT) + _rdb_save_len(node_discriminant) +
            _rdb_save_len(RDB_MODULE_OPCODE_UINT) + _rdb_save_len(length))

    payload = (bytes([RDB_TYPE_MODULE_2]) +
               (bytes([0x81]) + struct.pack('>Q', module_id_encver0)) +
               body + rdb_version)
    return payload + struct.pack('<Q', _crc64_jones(payload))


def _build_nested_legacy_array_payload(genuine_dump, depth):
    """Forge a valid encver=0 payload containing `depth` single-item arrays."""
    assert genuine_dump[0] == RDB_TYPE_MODULE_2, \
        "expected RDB_TYPE_MODULE_2, got 0x%02x" % genuine_dump[0]
    module_id, _ = _rdb_load_len(genuine_dump, 1)
    module_id_encver0 = module_id & 0xFFFFFFFFFFFFFC00
    rdb_version = genuine_dump[-10:-8]

    array = (_rdb_save_len(RDB_MODULE_OPCODE_UINT) + _rdb_save_len(NODETYPE_ARRAY) +
             _rdb_save_len(RDB_MODULE_OPCODE_UINT) + _rdb_save_len(1))
    leaf = _rdb_save_len(RDB_MODULE_OPCODE_UINT) + _rdb_save_len(NODETYPE_NULL)
    body = (array * depth) + leaf + _rdb_save_len(RDB_MODULE_OPCODE_EOF)
    payload = (bytes([RDB_TYPE_MODULE_2]) +
               bytes([0x81]) + struct.pack('>Q', module_id_encver0) +
               body + rdb_version)
    return payload + struct.pack('<Q', _crc64_jones(payload))


def _build_json_text_restore_payload(genuine_dump, encver, json_text):
    """Forge an encver 2 or 3 payload containing JSON text."""
    assert encver in (2, 3)
    module_id, _ = _rdb_load_len(genuine_dump, 1)
    module_id = (module_id & 0xFFFFFFFFFFFFFC00) | encver
    rdb_version = genuine_dump[-10:-8]

    body = (_rdb_save_len(RDB_MODULE_OPCODE_STRING) +
            _rdb_save_len(len(json_text)) + json_text)
    if encver == 2:
        body += _rdb_save_len(RDB_MODULE_OPCODE_UINT) + _rdb_save_len(0)
    body += _rdb_save_len(RDB_MODULE_OPCODE_EOF)

    payload = (bytes([RDB_TYPE_MODULE_2]) +
               bytes([0x81]) + struct.pack('>Q', module_id) +
               body + rdb_version)
    return payload + struct.pack('<Q', _crc64_jones(payload))


def _assert_legacy_restore_rejected(env, node_discriminant, length):
    """Craft an encver=0 RESTORE payload, assert it errors (not abort) and the server lives."""
    env.skipOnCluster()
    if env.useAof:
        env.skip()

    conn = env.getConnection()
    conn.execute_command('JSON.SET', 'tmp', '$', '[0]')
    genuine_dump = conn.execute_command('DUMP', 'tmp', NEVER_DECODE=True)

    payload = _build_legacy_restore_payload(genuine_dump, node_discriminant, length)

    # Must be rejected with an error, NOT abort the server.
    try:
        conn.execute_command('RESTORE', 'evil', '0', payload)
        env.assertTrue(False, message="RESTORE of crafted legacy payload should have failed")
    except redis.exceptions.ResponseError:
        pass

    # The server must still be alive and serving after the rejected RESTORE.
    env.assertEqual(conn.execute_command('PING'), True)
    conn.execute_command('JSON.SET', 'after', '$', '{"ok":1}')
    env.assertEqual(json.loads(conn.execute_command('JSON.GET', 'after')), {"ok": 1})


def testRestoreLegacyRdbHugeArrayDoesNotCrash(env):
    # 2^62 overflows isize::MAX: try_reserve_exact must turn the abort into a recoverable
    # error rather than SIGABRT (VDP-4660 / MOD-15901).
    _assert_legacy_restore_rejected(env, NODETYPE_ARRAY, 2 ** 62)


def testRestoreLegacyRdbDepthLimit(env):
    env.skipOnCluster()
    if env.useAof:
        env.skip()

    conn = env.getConnection()
    env.assertEqual(
        conn.execute_command('CONFIG', 'GET', 'json-legacy-rdb-depth-limit'),
        ['json-legacy-rdb-depth-limit', 'no'])

    conn.execute_command('JSON.SET', 'tmp', '$', '[0]')
    genuine_dump = conn.execute_command('DUMP', 'tmp', NEVER_DECODE=True)

    depth_129 = _build_nested_legacy_array_payload(genuine_dump, 129)
    env.assertEqual(conn.execute_command('RESTORE', 'legacy-depth-129', '0', depth_129), 'OK')
    conn.execute_command('DEL', 'legacy-depth-129')

    conn.execute_command('CONFIG', 'SET', 'json-legacy-rdb-depth-limit', 'yes')

    depth_127 = _build_nested_legacy_array_payload(genuine_dump, 127)
    env.assertEqual(conn.execute_command('RESTORE', 'legacy-depth-127', '0', depth_127), 'OK')

    depth_128 = _build_nested_legacy_array_payload(genuine_dump, 128)
    try:
        conn.execute_command('RESTORE', 'legacy-depth-128', '0', depth_128)
        env.assertTrue(False, message="legacy RDB document deeper than 128 should have been rejected")
    except redis.exceptions.ResponseError:
        pass

    env.assertEqual(conn.execute_command('PING'), True)
    conn.execute_command('CONFIG', 'SET', 'json-legacy-rdb-depth-limit', 'no')


def testRestoreDepthLimitForAllEncodingVersions(env):
    env.skipOnCluster()
    if env.useAof:
        env.skip()

    conn = env.getConnection()
    conn.execute_command('CONFIG', 'SET', 'json-legacy-rdb-depth-limit', 'no')
    conn.execute_command('JSON.SET', 'tmp', '$', '[0]')
    genuine_dump = conn.execute_command('DUMP', 'tmp', NEVER_DECODE=True)

    depth = 300
    encver0 = _build_nested_legacy_array_payload(genuine_dump, depth)
    json_text = (b'[' * depth) + b'null' + (b']' * depth)
    encver2 = _build_json_text_restore_payload(genuine_dump, 2, json_text)
    encver3 = _build_json_text_restore_payload(genuine_dump, 3, json_text)

    # Create a genuine encver 4 payload for the same over-deep value.
    env.assertEqual(conn.execute_command('RESTORE', 'encver4-source', '0', encver0), 'OK')
    encver4 = conn.execute_command('DUMP', 'encver4-source', NEVER_DECODE=True)
    conn.execute_command('DEL', 'encver4-source')

    payloads = {0: encver0, 2: encver2, 3: encver3, 4: encver4}

    conn.execute_command('CONFIG', 'SET', 'json-legacy-rdb-depth-limit', 'yes')
    for encver, payload in payloads.items():
        try:
            conn.execute_command('RESTORE', 'depth-on-{}'.format(encver), '0', payload)
            env.assertTrue(False, message="encver {} should reject depth {} when enabled".format(encver, depth))
        except redis.exceptions.ResponseError:
            pass

    conn.execute_command('CONFIG', 'SET', 'json-legacy-rdb-depth-limit', 'no')
    for encver, payload in payloads.items():
        env.assertEqual(
            conn.execute_command('RESTORE', 'depth-off-{}'.format(encver), '0', payload),
            'OK')

    env.assertEqual(conn.execute_command('PING'), True)


def testSetBSON(env):
    r = env
    bson = open(os.path.join(JSON_PATH , 'bson_bytes_1.bson'), 'rb').read()
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', bson, 'FORMAT', 'BSON'))
    r.expect('JSON.GET', 'test', *docs['values'].keys()).raiseError()

def testSetBSONTrailingBytes(env):
    # The argument must be exactly one BSON document: bytes past its declared length are rejected
    valid = bytes.fromhex('0c0000001061000100000000')  # {"a": 1}, declared length 12
    env.expect('JSON.SET', 'valid', '$', valid, 'FORMAT', 'BSON').ok()
    env.expect('JSON.SET', 'trailing', '$', valid + b'X', 'FORMAT', 'BSON').raiseError()
    env.expect('JSON.SET', 'trailing', '$', valid + valid, 'FORMAT', 'BSON').raiseError()
    env.expect('EXISTS', 'trailing').equal(0)

def testMgetCommand(env):
    """Test REJSON.MGET command"""
    r = env

    # Set up a few keys
    for d in range(0, 5):
        key = '{{doc}}:{}'.format(d)
        r.cmd('DEL', key)
        r.expect('JSON.SET', key, '.', json.dumps(docs['basic'])).ok()

    # Test an MGET that succeeds on all keys
    raw = r.execute_command('JSON.MGET', *['{{doc}}:{}'.format(d) for d in range(0, 5)] + ['.'])
    r.assertEqual(len(raw), 5)
    for d in range(0, 5):
        key = '{{doc}}:{}'.format(d)
        r.assertEqual(json.loads(raw[d]), docs['basic'], d)

    # Test an MGET that fails for one key
    r.cmd('DEL', 'test')
    r.assertOk(r.execute_command('JSON.SET', '{doc}:test', '.', '{"bool":false}'))
    raw = r.execute_command('JSON.MGET', '{doc}:test', '{doc}:0', '{doc}:foo', '.bool')
    r.assertEqual(len(raw), 3)
    r.assertFalse(json.loads(raw[0]))
    r.assertTrue(json.loads(raw[1]))
    r.assertEqual(raw[2], None)

    # Test that MGET on missing path
    raw = r.execute_command('JSON.MGET', '{doc}:0', '{doc}:1', '42isnotapath')
    r.assertEqual(len(raw), 2)
    r.assertEqual(raw[0], None)
    r.assertEqual(raw[1], None)

    # Test that MGET fails on path errors
    r.cmd('DEL', '{doc}:test')
    r.assertOk(r.execute_command('JSON.SET', '{doc}:test', '.', '{"bull":4.2}'))
    raw = r.execute_command('JSON.MGET', '{doc}:0', '{doc}:test', '{doc}:1', '.bool')
    r.assertEqual(len(raw), 3)
    r.assertTrue(json.loads(raw[0]))
    r.assertEqual(raw[1], None)
    r.assertTrue(json.loads(raw[2]))

def testToggleCommand(env):
    """Test REJSON.TOGGLE command"""
    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"foo":true}'))
    r.assertEqual(r.execute_command('JSON.TOGGLE','test','.foo'), 'false')
    r.assertEqual(r.execute_command('JSON.TOGGLE','test','.foo'), 'true')

    # Test Toggeling Empty Path
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"foo":"bar"}'))
    r.expect('JSON.TOGGLE', 'test', '.bar').raiseError()

    # Test Toggeling Non Boolean
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"foo":"bar"}'))
    r.expect('JSON.TOGGLE','test','.foo').raiseError()

def testMutateCommaNamedSiblings(env):
    # A member whose name contains a comma is a sibling, not nested under the prefix member
    env.expect('JSON.SET', 'k', '$', '{"a":1,"a,b":2}').ok()
    env.expect('JSON.SET', 'k', '$..*', '0').ok()
    env.expect('JSON.GET', 'k', '$').equal('[{"a":0,"a,b":0}]')
    env.expect('JSON.DEL', 'k', '$..*').equal(2)
    env.expect('EXISTS', 'k').equal(0)

    # Real nesting is still collapsed to the top-most ancestor
    env.expect('JSON.SET', 'k', '$', '{"a":{"b":1},"a,b":2}').ok()
    env.expect('JSON.DEL', 'k', '$..*').equal(2)
    env.expect('EXISTS', 'k').equal(0)

def testDelCommand(env):
    """Test REJSON.DEL command"""
    r = env
    # Test deleting an empty object
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{}'))
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.'), 1)
    assertNotExists(r, 'test')

    # Test deleting an empty object
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"foo": "bar", "baz": "qux"}'))
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.baz'), 1)
    r.assertEqual(r.execute_command('JSON.OBJLEN', 'test', '.'), 1)
    r.assertIsNone(r.execute_command('JSON.TYPE', 'test', '.baz'))
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.foo'), 1)
    r.assertIsNone(r.execute_command('JSON.GET', 'test'))

    # Test deleting some keys from an object
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{}'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.foo', '"bar"'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.baz', '"qux"'))
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.baz'), 1)
    r.assertEqual(r.execute_command('JSON.OBJLEN', 'test', '.'), 1)
    r.assertIsNone(r.execute_command('JSON.TYPE', 'test', '.baz'))
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.foo'), 1)
    r.assertIsNone(r.execute_command('JSON.GET', 'test'))

    # Test with an array
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{}'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.foo', '"bar"'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.baz', '"qux"'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '.arr', '[1.2,1,2]'))
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.arr[1]'), 1)
    r.assertEqual(r.execute_command('JSON.OBJLEN', 'test', '.'), 3)
    r.assertEqual(r.execute_command('JSON.ARRLEN', 'test', '.arr'), 2)
    r.assertEqual(r.execute_command('JSON.TYPE', 'test', '.arr'), 'array')
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.arr'), 1)
    r.assertEqual(r.execute_command('JSON.OBJLEN', 'test', '.'), 2)
    r.assertEqual(r.execute_command('JSON.DEL', 'test', '.'), 1)
    r.assertIsNone(r.execute_command('JSON.GET', 'test'))

def test_json_del_repeated_targets(env):
    cases = [
        ([1, 2, 3, 4], '$[0,0]', [2, 3, 4], 1),
        ([1, 2, 3, 4], '$[1,1,1]', [1, 3, 4], 1),
        ([1, 2, 3, 4], '$[0,-4]', [2, 3, 4], 1),
        ([1, 2, 3, 4], '$[0,2,0]', [2, 4], 2),
        ({'a': [1, 2, 3]}, '$.a[0,0]', {'a': [2, 3]}, 1),
        ({'a': [1, 2], 'b': 3}, '$["a","a"]', {'b': 3}, 1),
        ({'1': [1, 2, 3], '01': [4, 5, 6]}, '$["1","01","1"][0]',
         {'1': [2, 3], '01': [5, 6]}, 2),
    ]
    for command in ('JSON.DEL', 'JSON.FORGET'):
        for document, path, expected, deleted in cases:
            env.expect('JSON.SET', 'k', '$', json.dumps(document)).ok()
            env.expect(command, 'k', path).equal(deleted)
            env.assertEqual(json.loads(env.cmd('JSON.GET', 'k')), expected)


def test_json_set_repeated_numeric_named_targets(env):
    for command in ('JSON.SET', 'JSON.MSET'):
        env.expect('JSON.SET', 'k', '$',
                   '{"1":[1,2,3],"01":[4,5,6]}').ok()
        env.expect(command, 'k', '$["1","01","1"][0]', '9').ok()
        env.assertEqual(json.loads(env.cmd('JSON.GET', 'k')),
                        {'1': [9, 2, 3], '01': [9, 5, 6]})


def testObjectCRUD(env):
    r = env

    # Create an object
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{ }'))
    r.assertEqual('object', r.execute_command('JSON.TYPE', 'test', '.'))
    r.assertEqual(0, r.execute_command('JSON.OBJLEN', 'test', '.'))
    raw = r.execute_command('JSON.GET', 'test')
    data = json.loads(raw)
    r.assertEqual(data, {})

    # Test failure to access a non-existing element
    r.expect('JSON.GET', 'test', '.foo').raiseError()

    # Test setting a key in the oject
    r.assertOk(r.execute_command('JSON.SET', 'test', '.foo', '"bar"'))
    r.assertEqual(1, r.execute_command('JSON.OBJLEN', 'test', '.'))
    raw = r.execute_command('JSON.GET', 'test', '.')
    data = json.loads(raw)
    r.assertEqual(data, {u'foo': u'bar'})

    # Test replacing a key's value in the object
    r.assertOk(r.execute_command('JSON.SET', 'test', '.foo', '"baz"'))
    raw = r.execute_command('JSON.GET', 'test', '.')
    data = json.loads(raw)
    r.assertEqual(data, {u'foo': u'baz'})

    # Test adding another key to the object
    r.assertOk(r.execute_command('JSON.SET', 'test', '.boo', '"far"'))
    r.assertEqual(2, r.execute_command('JSON.OBJLEN', 'test', '.'))
    raw = r.execute_command('JSON.GET', 'test', '.')
    data = json.loads(raw)
    r.assertEqual(data, {u'foo': u'baz', u'boo': u'far'})

    # Test deleting a key from the object
    r.assertEqual(1, r.execute_command('JSON.DEL', 'test', '.foo'))
    raw = r.execute_command('JSON.GET', 'test', '.')
    data = json.loads(raw)
    r.assertEqual(data, {u'boo': u'far'})

    # Test replacing the object
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"foo": "bar"}'))
    raw = r.execute_command('JSON.GET', 'test', '.')
    data = json.loads(raw)
    r.assertEqual(data, {u'foo': u'bar'})

    # Test deleting the object
    r.assertEqual(1, r.execute_command('JSON.DEL', 'test', '.'))
    r.assertIsNone(r.execute_command('JSON.GET', 'test', '.'))

    # Test deleting with default (root) path
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"foo": "bar"}'))
    r.assertEqual(1, r.execute_command('JSON.DEL', 'test'))
    r.assertIsNone(r.execute_command('JSON.GET', 'test', '.'))

def testClear(env):
    """Test JSON.CLEAR command"""

    r = env
    multi_content = r'{"n":42,"s":"42","arr":[{"n":44},"s",{"n":{"a":1,"b":2}},{"n2":{"x":3.02,"n":["to","be","cleared",4],"y":4.91}},null]}'
    r.expect('JSON.SET', 'test', '.', multi_content).ok()

    # Test get multi results (using .. recursive descent)
    r.expect('JSON.GET', 'test', '$..n').equal(r'[42,44,{"a":1,"b":2},["to","be","cleared",4]]')

    # Make sure specific obj content exists before clear
    obj_content = r'[{"a":1,"b":2}]'
    obj_content_legacy = r'{"a":1,"b":2}'
    r.expect('JSON.GET', 'test', '$.arr[2].n').equal(obj_content)
    r.expect('JSON.GET', 'test', '.arr[2].n').equal(obj_content_legacy)
    # Make sure specific arr content exists before clear
    arr_content = r'[["to","be","cleared",4]]'
    arr_content_legacy = r'["to","be","cleared",4]'
    r.expect('JSON.GET', 'test', '$.arr[3].n2.n').equal(arr_content)
    r.expect('JSON.GET', 'test', '.arr[3].n2.n').equal(arr_content_legacy)

    # Clear obj and arr with specific paths
    r.expect('JSON.CLEAR', 'test', '$.arr[2].n').equal(1)
    r.expect('JSON.CLEAR', 'test', '$.arr[3].n2.n').equal(1)

    # No clear on inappropriate path (not null)
    r.expect('JSON.CLEAR', 'test', '$.arr[4]').equal(0)

    # Make sure specific obj content was cleared
    r.expect('JSON.GET', 'test', '$.arr[2].n').equal('[{}]')
    r.expect('JSON.GET', 'test', '.arr[2].n').equal('{}')
    # Make sure specific arr content was cleared
    r.expect('JSON.GET', 'test', '$.arr[3].n2.n').equal('[[]]')
    r.expect('JSON.GET', 'test', '.arr[3].n2.n').equal('[]')

    # Make sure only appropriate content (obj and arr) was cleared
    r.expect('JSON.GET', 'test', '$..n').equal('[42,44,{},[]]')

    # Clear dynamic path
    r.expect('JSON.SET', 'test', '.', r'{"n":42,"s":"42","arr":[{"n":44},"s",{"n":{"a":1,"b":2}},{"n2":{"x":3.02,"n":["to","be","cleared",4],"y":4.91}}]}') \
        .ok()
    r.expect('JSON.CLEAR', 'test', '$.arr.*').equal(3)
    r.expect('JSON.GET', 'test', '$').equal('[{"n":42,"s":"42","arr":[{},"s",{},{}]}]')

    # Clear root
    r.expect('JSON.SET', 'test', '.', r'{"n":42,"s":"42","arr":[{"n":44},"s",{"n":{"a":1,"b":2}},{"n2":{"x":3.02,"n":["to","be","cleared",4],"y":4.91}}]}') \
        .ok()
    r.expect('JSON.CLEAR', 'test', '$', '$.arr[2].n').raiseError()
    r.expect('JSON.CLEAR', 'test', '$').equal(1)
    r.expect('JSON.GET', 'test', '$').equal('[{}]')

    r.expect('JSON.SET', 'test', '$', obj_content_legacy).ok()
    r.expect('JSON.CLEAR', 'test').equal(1)
    r.expect('JSON.GET', 'test', '$').equal('[{}]')

    # Clear none existing path
    r.expect('JSON.SET', 'test', '.', r'{"a":[1,2], "b":{"c":"d"}}').ok()
    r.expect('JSON.CLEAR', 'test', '$.c').equal(0)
    r.expect('JSON.GET', 'test', '$').equal('[{"a":[1,2],"b":{"c":"d"}}]')

    r.expect('JSON.CLEAR', 'test', '$.b..a').equal(0)
    r.expect('JSON.GET', 'test', '$').equal('[{"a":[1,2],"b":{"c":"d"}}]')

    # Key doesn't exist
    r.expect('JSON.CLEAR', 'not_test_key', '$').raiseError()

def test_clear_nested_matches_counts_only_outermost_paths(env):
    for document, path, expected in [
        ('{"a":{"b":{"c":1}},"n":5}', '$..*', '{"a":{},"n":0}'),
        ('[[1,[2]],3]', '$..[*]', '[[],0]'),
    ]:
        env.expect('JSON.SET', 'doc', '$', document).ok()
        env.expect('JSON.CLEAR', 'doc', path).equal(2)
        env.expect('JSON.GET', 'doc').equal(expected)
        if env.useSlaves and not env.isCluster():
            env.expect('WAIT', 1, 10000).equal(1)
            env.assertEqual(env.getSlaveConnection().execute_command('JSON.GET', 'doc'), expected)
        if env.useAof and not env.isCluster():
            env.expect('DEBUG', 'LOADAOF').ok()
            env.expect('JSON.GET', 'doc').equal(expected)


def testClearScalar(env):
    """Test JSON.CLEAR command for scalars"""

    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '$', json.dumps(docs['basic'])))
    # Clear numeric values
    r.assertEqual(r.execute_command('JSON.CLEAR', 'test', '$.int'), 1)
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$.int'), '[0]')

    r.assertEqual(r.execute_command('JSON.CLEAR', 'test', '$.num'), 1)
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$.num'), '[0.0]')

    r.assertEqual(r.execute_command('JSON.CLEAR', 'test', '$..a'), 1)
    r.assertEqual(r.execute_command('JSON.GET', 'test', '$..a'), '[0]')

    r.assertOk(r.execute_command('JSON.SET', 'test', '$', json.dumps(docs['scalars'])))
    r.assertEqual(r.execute_command('JSON.CLEAR', 'test', '$.*'), 2)
    res = r.execute_command('JSON.GET', 'test', '$.*')
    r.assertEqual(json.loads(res), ['string value', None, True, 0, 0])

    # Do not clear already cleared values
    r.assertEqual(r.execute_command('JSON.CLEAR', 'test', '$.*'), 0)

    # Do not clear null scalar
    r.assertEqual(r.execute_command('JSON.CLEAR', 'test', '$.NoneType'), 0)


def testClearPreservesNumericType(env):
    for delta, expected in [('6', '0'), ('-6', '0'), ('6.2', '0.0')]:
        for initial, path in [('4', '.'), ('{"field":4}', '.field')]:
            env.expect('JSON.SET', 'test', '.', initial).ok()
            env.cmd('JSON.NUMINCRBY', 'test', path, delta)
            env.expect('JSON.CLEAR', 'test', path).equal(1)
            env.expect('JSON.GET', 'test', path).equal(expected)
            env.expect('JSON.CLEAR', 'test', path).equal(0)
            env.expect('JSON.GET', 'test', path).equal(expected)


def testArrayCRUD(env):
    """Test JSON Array CRUDness"""

    r = env

    # Test creation of an empty array
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '[]'))
    r.assertEqual('array', r.execute_command('JSON.TYPE', 'test', '.'))
    r.assertEqual(0, r.execute_command('JSON.ARRLEN', 'test', '.'))

    # Test failure of setting an element at different positons in an empty array
    r.expect('JSON.SET', 'test', '[0]', 0).raiseError()
    r.expect('JSON.SET', 'test', '[19]', 0).raiseError()
    r.expect('JSON.SET', 'test', '[-1]', 0).raiseError()

    # Test appending and inserting elements to the array
    r.assertEqual(1, r.execute_command('JSON.ARRAPPEND', 'test', '.', 1))
    r.assertEqual(1, r.execute_command('JSON.ARRLEN', 'test', '.'))
    r.assertEqual(2, r.execute_command('JSON.ARRINSERT', 'test', '.', 0, -1))
    r.assertEqual(2, r.execute_command('JSON.ARRLEN', 'test', '.'))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([-1, 1, ], data)
    r.assertEqual(3, r.execute_command('JSON.ARRINSERT', 'test', '.', -1, 0))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([-1, 0, 1, ], data)
    r.assertEqual(5, r.execute_command('JSON.ARRINSERT', 'test', '.', -3, -3, -2))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([-3, -2, -1, 0, 1, ], data)
    r.assertEqual(7, r.execute_command('JSON.ARRAPPEND', 'test', '.', 2, 3))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([-3, -2, -1, 0, 1, 2, 3], data)

    # Test replacing elements in the array
    r.assertOk(r.execute_command('JSON.SET', 'test', '[0]', '"-inf"'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '[-1]', '"+inf"'))
    r.assertOk(r.execute_command('JSON.SET', 'test', '[3]', 'null'))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([u'-inf', -2, -1, None, 1, 2, u'+inf'], data)

    # Test deleting from the array
    r.assertEqual(1, r.execute_command('JSON.DEL', 'test', '[1]'))
    r.assertEqual(1, r.execute_command('JSON.DEL', 'test', '[-2]'))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([u'-inf', -1, None, 1, u'+inf'], data)

    # TODO: Should not be needed once DEL works
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '["-inf", -1, null, 1, "+inf"]'))

    # Test trimming the array
    r.assertEqual(4, r.execute_command('JSON.ARRTRIM', 'test', '.', 1, -1))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([-1, None, 1, u'+inf'], data)
    r.assertEqual(3, r.execute_command('JSON.ARRTRIM', 'test', '.', 0, -2))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([-1, None, 1], data)
    r.assertEqual(1, r.execute_command('JSON.ARRTRIM', 'test', '.', 1, 1))
    data = json.loads(r.execute_command('JSON.GET', 'test', '.'))
    r.assertListEqual([None], data)

    # Test replacing the array
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '[true]'))
    r.assertEqual('array', r.execute_command('JSON.TYPE', 'test', '.'))
    r.assertEqual(1, r.execute_command('JSON.ARRLEN', 'test', '.'))
    r.assertEqual('true', r.execute_command('JSON.GET', 'test', '[0]'))

def testArrIndexCommand(env):
    """Test JSON.ARRINDEX command"""
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test',
                                    '.', '{ "arr": [0, 1, 2, 3, 2, 1, 0] }'))
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0), 0)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 3), 3)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 4), -1)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 1), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, -1), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 6), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 4, -0), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 5, -1), -1)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 5, 0), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 2, -2, 6), -1)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', '"foo"'), -1)

    r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', '.arr', 4, '[4]'), 8)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 3), 3)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 2, 3), 5)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', '[4]'), 4)

    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 1), 1)

    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '$.arr', 1), [1])
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '$.arr', 2, 1, 4), [2])
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '$.arr', 6), [-1])
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '$.arr', 3, 0, 2), [-1])


def testArrInsertCommand(env):
    """Test JSON.ARRINSERT command"""
    r = env

    for (initial_value, jpath) in [('{ "arr": [] }', '.arr'), ('[]', '.')]:
        r.assertOk(r.execute_command('JSON.SET', 'test', '.', initial_value))
        r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', jpath, 0, '1'), 1)
        r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', jpath, -1, '2'), 2)
        r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', jpath, -2, '3'), 3)
        r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', jpath, 3, '4'), 4)
        r.assertEqual(r.execute_command('JSON.GET', 'test', jpath), "[3,2,1,4]")

        r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', jpath, 1, '5'), 5)
        r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', jpath, -2, '6'), 6)
        r.assertEqual(r.execute_command('JSON.GET', 'test', jpath), "[3,5,2,6,1,4]")

        r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', jpath, -3, '7', '{"A":"Z"}', '9'), 9)
        r.assertEqual(r.execute_command('JSON.GET', 'test', jpath), '[3,5,2,7,{"A":"Z"},9,6,1,4]')

        r.expect('JSON.ARRINSERT', 'test', jpath, -10, '10').raiseError()

        # Value should remain
        r.assertEqual(r.execute_command('JSON.GET', 'test', jpath), '[3,5,2,7,{"A":"Z"},9,6,1,4]')
        r.expect('JSON.ARRINSERT', 'test', jpath, 10, '10').raiseError()

        # Value should remain
        r.assertEqual(r.execute_command('JSON.GET', 'test', jpath), '[3,5,2,7,{"A":"Z"},9,6,1,4]')


def testArrInsertOutOfBoundsIsAtomic(env):
    for path in ('$..y', '..y'):
        for index in (1, -1, 2, -2):
            doc = '{"a":{"y":[1,2]},"b":{"y":[]},"c":{"y":[3,4]}}'
            env.expect('JSON.SET', 'doc', '$', doc).ok()
            env.expect('JSON.ARRINSERT', 'doc', path, index, '99').raiseError().contains('index out of bounds')
            env.expect('JSON.GET', 'doc').equal(doc)


def testArrInsertDepthErrorIsAtomic(env):
    # The first array accepts the operand; the deeper target must reject it.
    operand = '[' * 125 + '0' + ']' * 125
    doc = '{"a":[],"b":{"c":[]}}'
    for path in ('$..*', '..*'):
        env.expect('JSON.SET', 'doc', '$', doc).ok()
        env.expect('JSON.ARRINSERT', 'doc', path, 0, operand).raiseError().contains('recursion limit exceeded')
        env.expect('JSON.GET', 'doc').equal(doc)


def testArrIndexMixCommand(env):
    """Test JSON.ARRINDEX command with mixed values"""
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test',
                                    '.', '{ "arr": [0, 1, 2, 3, 2, 1, 0, {"val": 4}, {"val": 9}, [3,4,8], ["a", "b", 8]] }'))
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0), 0)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 3), 3)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 4), -1)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 1), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, -5), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 6), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 4, -0), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 0, 5, -1), 6)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 2, -2, 6), -1)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', '"foo"'), -1)

    r.assertEqual(r.execute_command('JSON.ARRINSERT', 'test', '.arr', 4, '[4]'), 12)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 3), 3)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', 2, 3), 5)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', '[4]'), 4)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', '{\"val\":4}'), 8)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '$.arr', '{\"val\":9}'), [9])
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '.arr', '["a", "b", 8]'), 11)
    r.assertEqual(r.execute_command('JSON.ARRINDEX', 'test', '$.arr', '[3, 4, 8]'), [10])

def testArrTrimCommand(env):
    """Test JSON.ARRTRIM command"""

    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test',
                                    '.', '{ "arr": [0, 1, 2, 3, 2, 1, 0] }'))
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', 1, -2), 5)
    r.assertListEqual(json.loads(r.execute_command(
        'JSON.GET', 'test', '.arr')), [1, 2, 3, 2, 1])
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', 0, 99), 5)
    r.assertListEqual(json.loads(r.execute_command(
        'JSON.GET', 'test', '.arr')), [1, 2, 3, 2, 1])
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', 0, 2), 3)
    r.assertListEqual(json.loads(r.execute_command(
        'JSON.GET', 'test', '.arr')), [1, 2, 3])
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', 99, 2), 0)
    r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [])

    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', -1, 0), 0)

    r.assertOk(r.execute_command('JSON.SET', 'test',
                                 '.', '{ "arr": [0, 1, 2, 3, 2, 1, 0] }'))
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', -1, 0), 0)

    r.assertOk(r.execute_command('JSON.SET', 'test',
                                 '.', '{ "arr": [0, 1, 2, 3, 2, 1, 0] }'))
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', -4, 1), 0)


def testArrTrimExtremeIndices(env):

    r = env
    I64_MIN = -9223372036854775808
    I64_MAX = 9223372036854775807

    def reset():
        r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{ "arr": [10, 20, 30, 40, 50] }'))

    # `i64::MIN` is further from the end than the array is long, so it clamps to 0
    for path, res in [('.arr', 1), ('$.arr', [1])]:
        reset()
        r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', path, I64_MIN, I64_MIN), res)
        r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [10])

        reset()
        r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', path, 0, I64_MIN), res)
        r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [10])

    reset()
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', I64_MIN, -1), 5)
    r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [10, 20, 30, 40, 50])

    # `i64::MIN + 1` negates fine and clamps the same way
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', I64_MIN + 1, -1), 5)
    r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [10, 20, 30, 40, 50])

    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', 0, I64_MIN + 1), 1)
    r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [10])

    reset()
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', 0, I64_MAX), 5)
    r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [10, 20, 30, 40, 50])

    # start past the end of the array trims everything
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', I64_MAX, I64_MAX), 0)
    r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [])

    # an empty array stays empty instead of underflowing
    r.assertEqual(r.execute_command('JSON.ARRTRIM', 'test', '.arr', I64_MIN, I64_MIN), 0)
    r.assertListEqual(json.loads(r.execute_command('JSON.GET', 'test', '.arr')), [])


def testArrPopCommand(env):
    """Test JSON.ARRPOP command"""

    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test',
                                    '.', '[1,2,3,4,5,6,7,8,9]'))
    r.assertEqual('9', r.execute_command('JSON.ARRPOP', 'test'))
    r.assertEqual('8', r.execute_command('JSON.ARRPOP', 'test', '.'))
    r.assertEqual('7', r.execute_command('JSON.ARRPOP', 'test', '.', -1))
    r.assertEqual('5', r.execute_command('JSON.ARRPOP', 'test', '.', -2))
    r.assertEqual('1', r.execute_command('JSON.ARRPOP', 'test', '.', 0))
    r.assertEqual('4', r.execute_command('JSON.ARRPOP', 'test', '.', 2))
    r.assertEqual('6', r.execute_command('JSON.ARRPOP', 'test', '.', 99))
    r.assertEqual('2', r.execute_command('JSON.ARRPOP', 'test', '.', -99))
    r.assertEqual('3', r.execute_command('JSON.ARRPOP', 'test'))
    r.assertIsNone(r.execute_command('JSON.ARRPOP', 'test'))
    r.assertIsNone(r.execute_command('JSON.ARRPOP', 'test', '.'))
    r.assertIsNone(r.execute_command('JSON.ARRPOP', 'test', '.', 2))

def testArrPopErrors(env):
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test','.', '1'))
    r.expect('JSON.ARRPOP', 'test').error().contains("not an array")

def testArrPopNonIntegerIndex(env):
    # A supplied non-integer index must be rejected, leaving the document unchanged
    env.expect('JSON.SET', 'test', '$', '[10,20,30]').ok()
    for path in ['$', '.']:
        for index in ['not-an-integer', '1.5', '']:
            env.expect('JSON.ARRPOP', 'test', path, index).raiseError()
            env.expect('JSON.GET', 'test', '$').equal('[[10,20,30]]')

    # Omitting the index still defaults to the last element
    env.expect('JSON.ARRPOP', 'test', '$').equal(['30'])
    env.expect('JSON.ARRPOP', 'test', '.').equal('20')
    env.expect('JSON.GET', 'test', '$').equal('[[10]]')

def testArrWrongChars(env):
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test','.', '{"arr":[1,2]}'))
    r.expect('JSON.ARRINSERT', 'test', '.arr', 0, b'\x80abc').error().contains("Couldn't parse as UTF-8 string")
    r.expect('JSON.ARRAPPEND', 'test', '.arr', b'\x80abc').error().contains("Couldn't parse as UTF-8 string")

def testArrTrimErrors(env):
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test','.', '1'))
    r.expect('JSON.ARRTRIM', 'test', '.', '0', '1').error().contains("not an array")

def testTypeCommand(env):
    """Test JSON.TYPE command"""
    r = env
    for k, v in iter(docs['types'].items()):
        r.cmd('DEL', 'test')
        r.assertOk(r.execute_command('JSON.SET', 'test', '.', json.dumps(v)))
        reply = r.execute_command('JSON.TYPE', 'test', '.')
        r.assertEqual(reply, k)

def testLenCommands(env):
    """Test the JSON.ARRLEN, JSON.OBJLEN and JSON.STRLEN commands"""
    r = env

    # test that nothing is returned for empty keys
    r.assertEqual(r.execute_command('JSON.ARRLEN', 'foo', '.bar'), None)

    # test elements with valid lengths
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', json.dumps(docs['basic'])))
    r.assertEqual(r.execute_command('JSON.STRLEN', 'test', '.string'), 12)
    r.assertEqual(r.execute_command('JSON.OBJLEN', 'test', '.dict'), 3)
    r.assertEqual(r.execute_command('JSON.ARRLEN', 'test', '.arr'), 6)

    # test elements with undefined lengths
    r.expect('JSON.ARRLEN', 'test', '.bool').raiseError().contains("not an array")
    r.expect('JSON.STRLEN', 'test', '.none').raiseError().contains("expected string")
    r.expect('JSON.OBJLEN', 'test', '.int').raiseError().contains("expected object")
    r.expect('JSON.STRLEN', 'test', '.num').raiseError().contains("expected string")

    # test a non existing key
    r.expect('JSON.ARRLEN', 'test', '.foo').raiseError().contains("does not exist")

    # test an out of bounds index
    r.expect('JSON.ARRLEN', 'test', '.arr[999]').raiseError().contains("does not exist")

    # test an infinite index
    r.expect('JSON.ARRLEN', 'test', '.arr[-inf]').raiseError().contains("Error occurred")
    r.expect('JSON.ARRLEN', 'test', '.arr[4294967295]').raiseError().contains("does not exist")

def testObjKeysCommand(env):
    """Test JSON.OBJKEYS command"""
    r = env

    r.expect('JSON.SET', 'test', '.', json.dumps(docs['types'])).ok()
    data = r.execute_command('JSON.OBJKEYS', 'test', '.')
    r.assertEqual(len(data), len(docs['types']))
    for k in data:
        r.assertTrue(k in docs['types'], message=k)

    # test a wrong type
    r.expect('JSON.OBJKEYS', 'test', '.null').raiseError()

def testNumIncrCommand(env):
    """Test JSON.NUMINCRBY command"""
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{ "foo": 0, "bar": "baz" }'))
    r.assertEqual('1', r.execute_command('JSON.NUMINCRBY', 'test', '.foo', 1))
    r.assertEqual('1', r.execute_command('JSON.GET', 'test', '.foo'))
    r.assertEqual('3', r.execute_command('JSON.NUMINCRBY', 'test', '.foo', 2))
    r.assertEqual('3.5', r.execute_command('JSON.NUMINCRBY', 'test', '.foo', .5))

    # test a wrong type
    r.expect('JSON.NUMINCRBY', 'test', '.bar', 1).raiseError()

    # test a missing path
    r.expect('JSON.NUMINCRBY', 'test', '.fuzz', 1).raiseError()

    # test issue #9
    r.assertOk(r.execute_command('JSON.SET', 'num', '.', '0'))
    r.assertEqual('1', r.execute_command('JSON.NUMINCRBY', 'num', '.', 1))
    r.assertEqual('2.5', r.execute_command('JSON.NUMINCRBY', 'num', '.', 1.5))

    # test issue 55
    r.assertOk(r.execute_command('JSON.SET', 'foo', '.', '{"foo":0,"bar":42}'))
    # Get the document once
    r.execute_command('JSON.GET', 'foo', '.')
    r.assertEqual('1', r.execute_command('JSON.NUMINCRBY', 'foo', 'foo', 1))
    r.assertEqual('84', r.execute_command('JSON.NUMMULTBY', 'foo', 'bar', 2))
    res = json.loads(r.execute_command('JSON.GET', 'foo', '.'))
    r.assertEqual(1, res['foo'])
    r.assertEqual(84, res['bar'])

def testNumCommandOverflow(env):
    """Test JSON.NUMINCRBY and JSON.NUMMULTBY commands overflow """
    r = env

    # test overflow on root
    r.assertOk(r.execute_command('JSON.SET', 'big_num', '.', '1.6350000000001313e+308'))
    r.expect('JSON.NUMINCRBY', 'big_num', '.', '1.6350000000001313e+308').raiseError()
    r.expect('JSON.NUMMULTBY', 'big_num', '.', '2').raiseError()
    # (value remains)
    r.assertEqual(r.execute_command('JSON.GET', 'big_num', '.'), '1.6350000000001313e308')

    # test overflow on nested object value
    r.assertOk(r.execute_command('JSON.SET', 'nested_obj_big_num', '$', '{"l1":{"l2_a":1.6350000000001313e+308,"l2_b":2}}'))
    r.expect('JSON.NUMINCRBY', 'nested_obj_big_num', '$.l1.l2_a', '1.6350000000001313e+308').raiseError()
    r.expect('JSON.NUMMULTBY', 'nested_obj_big_num', '$.l1.l2_a', '2').raiseError()
    # (value remains)
    r.assertEqual(r.execute_command('JSON.GET', 'nested_obj_big_num', '$'), '[{"l1":{"l2_a":1.6350000000001313e308,"l2_b":2}}]')

    # test overflow on nested arr value
    r.assertOk(r.execute_command('JSON.SET', 'nested_arr_big_num', '$', '{"l1":{"l2":[0,1.6350000000001313e+308]}}'))
    r.expect('JSON.NUMINCRBY', 'nested_arr_big_num', '$.l1.l2[1]', '1.6350000000001313e+308').raiseError()
    r.expect('JSON.NUMMULTBY', 'nested_arr_big_num', '$.l1.l2[1]', '2').raiseError()
    # (value remains)
    r.assertEqual(r.execute_command('JSON.GET', 'nested_arr_big_num', '$'), '[{"l1":{"l2":[0,1.6350000000001313e308]}}]')


def testNumCommandIntegerOverflow(env):
    r = env
    MAX_I64 = 2**63 - 1
    MIN_I64 = -(2**63)

    r.expect('JSON.SET', 'int_ovf', '.', str(MAX_I64)).ok()
    r.expect('JSON.NUMINCRBY', 'int_ovf', '.', '1').raiseError().contains('overflow')
    r.expect('JSON.GET', 'int_ovf', '.').equal(str(MAX_I64))

    r.expect('JSON.SET', 'int_udf', '.', str(MIN_I64)).ok()
    r.expect('JSON.NUMINCRBY', 'int_udf', '.', '-1').raiseError().contains('overflow')
    r.expect('JSON.GET', 'int_udf', '.').equal(str(MIN_I64))

    r.expect('JSON.SET', 'mult_ovf', '.', str(MAX_I64)).ok()
    r.expect('JSON.NUMMULTBY', 'mult_ovf', '.', '2').raiseError().contains('overflow')
    r.expect('JSON.GET', 'mult_ovf', '.').equal(str(MAX_I64))

    r.expect('JSON.SET', 'mult_neg_ovf', '.', str(MIN_I64)).ok()
    r.expect('JSON.NUMMULTBY', 'mult_neg_ovf', '.', '2').raiseError().contains('overflow')
    r.expect('JSON.GET', 'mult_neg_ovf', '.').equal(str(MIN_I64))

    r.expect('JSON.SET', 'pow_ovf', '.', str(MAX_I64)).ok()  
    r.expect('JSON.NUMPOWBY', 'pow_ovf', '.', '2').raiseError().contains('overflow')  
    r.expect('JSON.GET', 'pow_ovf', '.').equal(str(MAX_I64))  


def testTypedArrayNumOpPromotionI8(env):
    """Test i8 typed array numeric operations promote on overflow"""
    r = env

    r.expect('JSON.SET', 'i8_max', '.', '[127]').ok()
    r.expect('JSON.NUMINCRBY', 'i8_max', '.[0]', 1).equal('128')
    r.expect('JSON.GET', 'i8_max', '.[0]').equal('128')

    r.expect('JSON.SET', 'i8_min', '.', '[-128]').ok()
    r.expect('JSON.NUMINCRBY', 'i8_min', '.[0]', -1).equal('-129')
    r.expect('JSON.GET', 'i8_min', '.[0]').equal('-129')

    r.expect('JSON.SET', 'mult_i8', '.', '[100]').ok()
    r.expect('JSON.NUMMULTBY', 'mult_i8', '.[0]', 2).equal('200')
    r.expect('JSON.GET', 'mult_i8', '.[0]').equal('200')

def testTypedArrayNumOpPromotionU8(env):
    """Test u8 typed array numeric operations promote on overflow"""
    r = env

    r.expect('JSON.SET', 'u8', '.', '[250]').ok()
    r.expect('JSON.NUMINCRBY', 'u8', '.[0]', 50).equal('300')
    r.expect('JSON.GET', 'u8', '.[0]').equal('300')

    r.expect('JSON.SET', 'mult_u8', '.', '[200]').ok()
    r.expect('JSON.NUMMULTBY', 'mult_u8', '.[0]', 2).equal('400')
    r.expect('JSON.GET', 'mult_u8', '.[0]').equal('400')

    # Multi-element array: promotion should preserve all elements
    r.expect('JSON.SET', 'multi', '.', '[1, 2, 250]').ok()
    r.expect('JSON.NUMINCRBY', 'multi', '.[2]', 50).equal('300')
    r.expect('JSON.GET', 'multi', '.').equal('[1,2,300]')

    # Subsequent operations on promoted array should work
    r.expect('JSON.NUMINCRBY', 'multi', '.[0]', 1000).equal('1001')
    r.expect('JSON.GET', 'multi', '.').equal('[1001,2,300]')

def testTypedArrayNumOpPromotionI16(env):
    """Test i16 typed array numeric operations promote on overflow"""
    r = env

    r.expect('JSON.SET', 'i16_max', '.', '[32767]').ok()
    r.expect('JSON.NUMINCRBY', 'i16_max', '.[0]', 1).equal('32768')
    r.expect('JSON.GET', 'i16_max', '.[0]').equal('32768')

def testTypedArrayNumOpPromotionU16(env):
    """Test u16 typed array numeric operations promote on overflow"""
    r = env

    r.expect('JSON.SET', 'u16_max', '.', '[65535]').ok()
    r.expect('JSON.NUMINCRBY', 'u16_max', '.[0]', 1).equal('65536')
    r.expect('JSON.GET', 'u16_max', '.[0]').equal('65536')

def testTypedArrayNumOpPromotionI32(env):
    """Test i32 typed array numeric operations promote on overflow"""
    r = env

    r.expect('JSON.SET', 'i32_max', '.', '[2147483647]').ok()
    r.expect('JSON.NUMINCRBY', 'i32_max', '.[0]', 1).equal('2147483648')
    r.expect('JSON.GET', 'i32_max', '.[0]').equal('2147483648')

def testTypedArrayNumOpPromotionU32(env):
    """Test u32 typed array numeric operations promote on overflow"""
    r = env

    r.expect('JSON.SET', 'u32_max', '.', '[4294967295]').ok()
    r.expect('JSON.NUMINCRBY', 'u32_max', '.[0]', 1).equal('4294967296')
    r.expect('JSON.GET', 'u32_max', '.[0]').equal('4294967296')

def testTypedArrayNumOpPromotionI64(env):
    """Test i64 typed array numeric operations promote on overflow"""
    r = env

    MAX_I64 = 2**63 - 1
    r.expect('JSON.SET', 'i64arr', '.', '[' + str(MAX_I64) + ']').ok()
    r.expect('JSON.NUMINCRBY', 'i64arr', '.[0]', 1).equal(str(MAX_I64 + 1))
    r.expect('JSON.GET', 'i64arr', '.[0]').equal(str(MAX_I64 + 1))

def testTypedArrayNumOpU64(env):
    """Test u64 typed array numeric operations with large values"""
    r = env

    U64_VAL = 2**63  # i64::MAX + 1, doesn't fit in i64

    # Increment should compute correctly
    r.expect('JSON.SET', 'u64_large', '.', '[' + str(U64_VAL) + ']').ok()
    r.expect('JSON.NUMINCRBY', 'u64_large', '.[0]', 1).equal(str(U64_VAL + 1))
    r.expect('JSON.GET', 'u64_large', '.[0]').equal(str(U64_VAL + 1))

    # Decrement should work correctly
    r.expect('JSON.SET', 'u64_dec', '.', '[' + str(U64_VAL) + ']').ok()
    r.expect('JSON.NUMINCRBY', 'u64_dec', '.[0]', -1).equal(str(U64_VAL - 1))
    r.expect('JSON.GET', 'u64_dec', '.[0]').equal(str(U64_VAL - 1))

    # Large u64 operand (> i64::MAX): multi-element array forces U64 type,
    # then increment a small element by a large u64 operand
    r.expect('JSON.SET', 'u64_both', '.', '[' + str(U64_VAL) + ', 5]').ok()
    r.expect('JSON.NUMINCRBY', 'u64_both', '.[1]', U64_VAL).equal(str(U64_VAL + 5))
    r.expect('JSON.GET', 'u64_both', '.[1]').equal(str(U64_VAL + 5))

    # Overflow should error
    U64_MAX = 2**64 - 1
    r.expect('JSON.SET', 'u64_ovf', '.', '[' + str(U64_MAX) + ']').ok()
    r.expect('JSON.NUMINCRBY', 'u64_ovf', '.[0]', 1).raiseError().contains('overflow')
    r.expect('JSON.GET', 'u64_ovf', '.[0]').equal(str(U64_MAX))

def testTypedArrayNumOpPromotionF16(env):
    """Test f16 typed array numeric operations promote on overflow"""
    r = env

    # f16 max is ~65504, adding 10000 to 60000 overflows f16 but fits f32/f64
    r.expect('JSON.SET', 'f16_ovf', '$', '[60000.0, 1.0]', 'FPHA', 'FP16').ok()
    r.expect('JSON.NUMINCRBY', 'f16_ovf', '$[0]', 10000.0).noError()
    res = r.execute_command('JSON.GET', 'f16_ovf', '$[0]')
    val = json.loads(res)[0]
    r.assertNotEqual(val, float('inf'))
    r.assertTrue(abs(val - 70000.0) / 70000.0 < 0.01)

def testTypedArrayNumOpPromotionBF16(env):
    """Test bf16 typed array numeric operations promote on overflow"""
    r = env

    # bf16 max is ~3.39e38, multiplying by 2 overflows bf16 but fits f64
    r.expect('JSON.SET', 'bf16_ovf', '$', '[3.0e38, 1.5]', 'FPHA', 'BF16').ok()
    r.expect('JSON.NUMMULTBY', 'bf16_ovf', '$[0]', 2).noError()
    res = r.execute_command('JSON.GET', 'bf16_ovf', '$[0]')
    val = json.loads(res)[0]
    r.assertNotEqual(val, float('inf'))
    r.assertTrue(abs(val - 6.0e38) / 6.0e38 < 0.1)

def testTypedArrayNumOpPromotionF32(env):
    """Test f32 typed array numeric operations promote on overflow"""
    r = env

    # f32 max is ~3.4e38, multiplying by 2 overflows f32 but fits f64
    r.expect('JSON.SET', 'f32_ovf', '$', '[3.0e38, 1.5]', 'FPHA', 'FP32').ok()
    r.expect('JSON.NUMMULTBY', 'f32_ovf', '$[0]', 2).noError()
    res = r.execute_command('JSON.GET', 'f32_ovf', '$[0]')
    val = json.loads(res)[0]
    r.assertNotEqual(val, float('inf'))
    r.assertTrue(abs(val - 6.0e38) / 6.0e38 < 1e-6)

def testTypedArrayNumOpOverflowF64(env):
    """Test f64 typed array numeric operations error on true overflow"""
    r = env

    # f64 overflow produces inf, which should error
    r.expect('JSON.SET', 'f64_ovf', '$', '[1.7e308, 1.0]', 'FPHA', 'FP64').ok()
    r.expect('JSON.NUMMULTBY', 'f64_ovf', '$[0]', 2).raiseError().contains('numeric overflow')


def testStrCommands(env):
    """Test JSON.STRAPPEND and JSON.STRLEN commands"""
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '"foo"'))
    r.assertEqual('string', r.execute_command('JSON.TYPE', 'test', '.'))
    r.assertEqual(3, r.execute_command('JSON.STRLEN', 'test', '.'))
    r.assertEqual(6, r.execute_command('JSON.STRAPPEND', 'test', '.', '"bar"'))
    r.assertEqual('"foobar"', r.execute_command('JSON.GET', 'test', '.'))

def testRespCommand(env):
    """Test JSON.RESP command"""
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test', '.', 'null'))
#   r.assertIsNone(r.execute_command('JSON.RESP', 'test'))
#   r.assertOk(r.execute_command('JSON.SET', 'test', '.', 'true'))
#   r.assertEquals('true', r.execute_command('JSON.RESP', 'test'))
#   r.assertOk(r.execute_command('JSON.SET', 'test', '.', 42))
#   r.assertEquals(42, r.execute_command('JSON.RESP', 'test'))
#   r.assertOk(r.execute_command('JSON.SET', 'test', '.', 2.5))
#   r.assertEquals('2.5', r.execute_command('JSON.RESP', 'test'))
#   r.assertOk(r.execute_command('JSON.SET', 'test', '.', '"foo"'))
#   r.assertEquals('foo', r.execute_command('JSON.RESP', 'test'))
#   r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"foo":"bar"}'))
#   resp = r.execute_command('JSON.RESP', 'test')
#   r.assertEqual(2, len(resp))
#   r.assertEqual('{', resp[0])
#   r.assertEqual(2, len(resp[1]))
#   r.assertEqual('foo', resp[1][0])
#   r.assertEqual('bar', resp[1][1])
#   r.assertOk(r.execute_command('JSON.SET', 'test', '.', '[1,2]'))
#   resp = r.execute_command('JSON.RESP', 'test')
#   r.assertEqual(3, len(resp))
#   r.assertEqual('[', resp[0])
#   r.assertEqual(1, resp[1])
#   r.assertEqual(2, resp[2])

# def testAllJSONCaseFiles(env):
#     """Test using all JSON test case files"""
#     r.maxDiff = None
#     with r.redis() as r:
#         r.client_setname(r._testMethodName)
#         r.flushdb()

#         for jsonfile in os.listdir(JSON_PATH):
#             if jsonfile.endswith('.json'):
#                 path = '{}/{}'.format(JSON_PATH, jsonfile)
#                 with open(path) as f:
#                     value = f.read()
#                     if jsonfile.startswith('pass-'):
#                         r.assertOk(r.execute_command('JSON.SET', jsonfile, '.', value), path)
#                     elif jsonfile.startswith('fail-'):
#                         r.expect('JSON.SET', jsonfile, '.', value).raiseError()
#                         assertNotExists(r, jsonfile, path)

def testSetGetComparePassJSONCaseFiles(env):
    """Test setting, getting, saving and loading passable JSON test case files"""
    env.skipOnSlave() # work around to avoid fail on "Background save already in progress"
    r = env

    for jsonfile in os.listdir(JSON_PATH):
        r.maxDiff = None
        if jsonfile.startswith('pass-') and jsonfile.endswith('.json') and jsonfile not in json_ignore:
            path = '{}/{}'.format(JSON_PATH, jsonfile)
            r.flush()
            with open(path) as f:
                value = f.read()
                r.expect('JSON.SET', jsonfile, '.', value).ok()
                d1 = json.loads(value)
                for _ in r.retry_with_rdb_reload():
                    r.assertExists(jsonfile)
                    raw = r.execute_command('JSON.GET', jsonfile)
                    d2 = json.loads(raw)
                    r.assertEqual(d1, d2, message=path)

def test_json_set_stores_doubles_exactly(env):
    """JSON.SET parses doubles exactly, so JSON.GET returns the value it was given (https://github.com/RedisJSON/RedisJSON/issues/1690)"""
    # Without exact parsing, each of these was stored as an adjacent double, e.g. 0.9999999999999999 as 1.0.
    for value in ['0.9999999999999999', '0.36995516654807925', '0.47274908866546683', '0.9210986675838745', '0.9355867217045211', '0.09745430973087721']:
        env.expect('JSON.SET', 'doc', '$', value).ok()
        env.expect('JSON.GET', 'doc', '$').equal(f'[{value}]')

def testIssue_13(env):
    """https://github.com/RedisJSON/RedisJSON/issues/13"""
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test', '.', json.dumps(docs['simple'])))
    # This shouldn't crash Redis
    r.execute_command('JSON.GET', 'test', 'foo', 'foo')

def testIssue_74(env):
    """https://github.com/RedisJSON/RedisJSON2/issues/74"""
    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{}'))
    # This shouldn't crash Redis
    r.expect('JSON.SET', 'test', '$a', '12').equal("OK")    # using legacy path
    r.expect('JSON.GET', 'test', '$a').equal('12')          # using legacy path
    r.expect('JSON.GET', 'test', '$.$a').equal('[12]')

def testDoubleParse(env):
    r = env
    r.cmd('JSON.SET', 'dblNum', '.', '[1512060373.222988]')
    res = r.cmd('JSON.GET', 'dblNum', '[0]')
    r.assertEqual(1512060373.222988, float(res))
    r.assertEqual('1512060373.222988', res)

def testIssue_80(env):
    """https://github.com/RedisJSON/RedisJSON2/issues/80"""
    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '[{"code":"1"}, {"code":"2"}]'))
    r.execute_command('JSON.GET', 'test', '.[?(@.code=="2")]')

    # This shouldn't crash Redis
    r.execute_command('JSON.GET', 'test', '$.[?(@.code=="2")]')


def testMultiPathResults(env):
    env.expect("JSON.SET", "k", '$', '[1,2,3]').ok()
    env.expect("JSON.GET", "k", '$[*]').equal('[1,2,3]')
    env.expect("JSON.SET", "k", '$', '{"a":[1,2,3],"b":["c","d","e"],"c":"k"}').ok()
    env.expect("JSON.GET", "k", '$.*[0,2]').equal('[1,3,"c","e"]')

    # make sure legacy json path returns single result
    env.expect("JSON.GET", "k", '.*[0,2]').equal('1')


def testMultiPathGetInvalidSyntaxErrors(env):
    # A malformed path in a RESP2 multi-path JSON.GET must error, not be silently dropped
    env.expect("JSON.SET", "k", '$', '{"a":1}').ok()
    env.expect("JSON.GET", "k", '$.a[').raiseError()
    env.expect("JSON.GET", "k", '$.a', '$.a[').raiseError()
    env.expect("JSON.GET", "k", '$.a[', '$.a').raiseError()
    env.expect("JSON.GET", "k", '$.a', '$.missing', '$.a[').raiseError()

    # A valid path with no matches still appears with an empty result
    env.assertEqual(json.loads(env.cmd("JSON.GET", "k", '$.a', '$.missing')), {"$.a": [1], "$.missing": []})


def testMSET(env):
    env.expect("JSON.MSET", "a{s}", '$', '"a_val"').ok()
    env.expect("JSON.GET", "a{s}", '$').equal('["a_val"]')

    env.expect("JSON.MSET", "a{s}", '$', '{"aa":"a_val"}', "b{s}", '$', '{"bb":"b_val"}').ok()
    env.expect("JSON.MGET", "a{s}", "b{s}", '$').equal(['[{"aa":"a_val"}]', '[{"bb":"b_val"}]'])

    env.expect("JSON.MSET", "a{s}", '$.ab', '"a_val2"', "b{s}", '$..bb', '"b_val2"').ok()
    env.expect("JSON.MGET", "a{s}", "b{s}", '$').equal(['[{"aa":"a_val","ab":"a_val2"}]', '[{"bb":"b_val2"}]'])


def testMSET_Partial(env):
    # MSET doesn't stop processing on the first update that can't be applied
    # (later keys still get updated)... but since not every update in the
    # command succeeded, the overall reply must be nil, not OK.
    env.expect("JSON.SET", "a{s}", '$', '{"x": {"y":[10,20], "z":[30,40]}}').ok()
    env.expect("JSON.SET", "b{s}", '$', '{"x": 60}').ok()
    env.assertEqual(env.cmd("JSON.MSET", "a{s}", '$.x', '{}', "a{s}", '$.x.z[1]', '50', 'b{s}', '$.x', '70'), None)
    env.expect("JSON.GET", "a{s}", '$').equal('[{"x":{}}]')
    env.expect("JSON.GET", "b{s}", '$').equal('[{"x":70}]')

    # Update the same key twice with a failure in the middle
    env.expect("JSON.SET", "a{s}", '$', '{"x": {"y":[10,20], "z":[30,40]}}').ok()
    env.assertEqual(env.cmd("JSON.MSET", "a{s}", '$.x', '{}', "a{s}", '$.x.z[1]', '50', "a{s}",  '$.u', '70'), None)
    env.expect("JSON.GET", "a{s}", '$').equal('[{"x":{},"u":70}]')

def testMSET_FailsOverallIfAnyKeyFailed(env):
    # key a{s}: succeeds. key b{s}: path doesn't match anything -> fails.
    # key c{s}: succeeds. Overall reply must be nil, but a{s}/c{s} must still
    # be updated and notified/replicated -- only the reply reflects the
    # all-or-nothing contract, not the underlying per-key writes.
    env.expect("JSON.SET", "a{s}", '$', '{"x": 1}').ok()
    env.expect("JSON.SET", "b{s}", '$', '{"x": 1}').ok()
    env.expect("JSON.SET", "c{s}", '$', '{"x": 1}').ok()

    with env.getClusterConnectionIfNeeded() as r:
        r.execute_command('config', 'set', 'notify-keyspace-events', 'KEA')

        pubsub = r.pubsub()
        pubsub.psubscribe('__key*')

        time.sleep(1)
        env.assertEqual('psubscribe', pubsub.get_message(timeout=1)['type'])

        res = env.cmd(
            "JSON.MSET",
            "a{s}", '$.x', '2',
            "b{s}", '$.no.such.path', '2',  # missing intermediate object -> can't be created
            "c{s}", '$.x', '2',
        )
        env.assertEqual(res, None, message="JSON.MSET reported success even though key b{s} failed")

        env.expect("JSON.GET", "a{s}", '$').equal('[{"x":2}]')
        env.expect("JSON.GET", "b{s}", '$').equal('[{"x":1}]')
        env.expect("JSON.GET", "c{s}", '$').equal('[{"x":2}]')

        # Only a{s} and c{s} were actually updated -> only they get notified
        # (event name, then key name), b{s} gets nothing.
        for key in ('a{s}', 'c{s}'):
            msg = pubsub.get_message(timeout=1)
            env.assertEqual(msg['type'], 'pmessage')
            env.assertEqual(msg['data'], 'json.mset')
            msg = pubsub.get_message(timeout=1)
            env.assertEqual(msg['type'], 'pmessage')
            env.assertEqual(msg['data'], key)
        env.assertEqual(pubsub.get_message(timeout=1), None)

def testApplyUpdatesFoldDoesNotLoseEarlierSuccess(env):
    chain_depth = 100
    doc = '{"a":{"x":0},"b":' + ('{"n":' * chain_depth) + '{"x":0}' + ('}' * chain_depth) + '}'
    env.expect("JSON.SET", "foldbug", "$", doc).ok()

    # A value nested 60 arrays deep (calculate_value_depth() == 60).
    patch_nesting = 60
    patch = ('[' * patch_nesting) + '0' + (']' * patch_nesting)

    # '$..x' matches both "a.x" (path depth 2: shallow + patch = 62 < 128, succeeds)
    # and "b...x" (path depth 102: deep + patch = 162 >= 128, hits the recursion
    # limit, swallowed to Ok(false) by set_value()).
    res = env.cmd("JSON.SET", "foldbug", "$..x", patch)

    # Not every matched path succeeded, so the command must report failure...
    env.assertEqual(res, None, message="JSON.SET reported success even though one matched path failed")

    # ...but the path that DID succeed must still be applied...
    env.assertEqual(env.cmd("JSON.GET", "foldbug", "$.a.x"), '[' + patch + ']')

    if env.useSlaves:
        # ...and replicated, so master and replica don't diverge.
        env.cmd('WAIT', '1', '10000')
        slave_conn = env.getSlaveConnection()
        env.assertEqual(slave_conn.execute_command("JSON.GET", "foldbug", "$.a.x"), '[' + patch + ']')

def testMSET_Error(env):
    env.expect("JSON.SET", "a{s}", '$', '"a_val"').ok()

    env.expect("JSON.MSET", "a{s}").raiseError()
    # make sure value was not changed
    env.expect("JSON.GET", "a{s}", '$').equal('["a_val"]')

    env.expect("JSON.MSET", "a{s}", '$', '"a_val2"', "b{s}", '$').raiseError()
    # make sure value was not changed
    env.expect("JSON.GET", "a{s}", '$').equal('["a_val"]')
    env.expect("JSON.GET", "b{s}", '$').equal(None)

    env.expect("JSON.MSET", "a{s}", '$', '"a_val2"', "b{s}", '$.....a', '"b_val"').raiseError()
    # make sure value was not changed
    env.expect("JSON.GET", "a{s}", '$').equal('["a_val"]')
    env.expect("JSON.GET", "b{s}", '$').equal(None)

def testIssue_597(env):
    env.expect("JSON.SET", "test", ".", "[0]").ok()
    env.assertEqual(env.execute_command("JSON.SET", "test", ".[0]", "[0]", "NX"), None)
    env.expect("JSON.SET", "test", ".[1]", "[0]", "NX").raiseError()
    # make sure value was not changed
    env.expect("JSON.GET", "test", ".").equal('[0]')

def testCrashInParserMOD2099(env):

    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '$', '{"a":{"x":{"i":10}}, "b":{"x":{"i":20, "j":5}}}'))

    res = r.execute_command('JSON.GET', 'test', '$..x[?(@>10)]')
    r.assertEqual(res, '[20]')

    res = r.execute_command('JSON.GET', 'test', '$..x[?($>10)]')
    r.assertEqual(res, '[]')


def testInfoEverything(env):

    r = env
    res = r.execute_command('INFO', 'EVERYTHING')
    r.assertFalse(res['modules'] is None)

def testCopyCommand(env):
    """Test COPY command and make sure behavior of json keys is similar to hash keys"""

    env.skipOnCluster()
    env.skipOnVersionSmaller('6.2')
    r = env

    values = {"foo": "bar", "fu": "wunderbar"}

    ### Copy json to a new key (from json1 to json2)
    r.assertOk(r.execute_command('JSON.SET', 'json1', '$', json.dumps(values)))
    r.assertTrue(r.execute_command('COPY', 'json1', 'json2'))
    # Check new values
    res = r.execute_command('JSON.GET', 'json1', '$')
    r.assertEqual(json.loads(res), [values])
    res = r.execute_command('JSON.GET', 'json2', '$')
    r.assertEqual(json.loads(res), [values])

    ### Copy hash to a new key (from hash1 to hash2)
    hash_values = list(reduce(lambda acc, v: acc + v, values.items()))
    r.assertEqual(r.execute_command('HSET', 'hash1', *hash_values), int(len(hash_values) / 2))
    r.assertTrue(r.execute_command('COPY', 'hash1', 'hash2'))
    # Check new values
    r.assertEqual(r.execute_command('HGETALL', 'hash1'), values)
    r.assertEqual(r.execute_command('HGETALL', 'hash2'), values)

    new_values = {"ganz": "neue"}

    ### Copy hash to an existing key
    hash_values = list(reduce(lambda acc, v: acc + v, new_values.items()))
    r.assertEqual(r.execute_command('HSET', 'hash3', *hash_values), int(len(hash_values) / 2))
    # Do not overwrite without REPLACE (from hash to hash)
    r.assertFalse(r.execute_command('COPY', 'hash3', 'hash2'))
    # Do not overwrite without REPLACE (from hash to json)
    r.assertFalse(r.execute_command('COPY', 'hash3', 'json2'))
    # Overwrite with REPLACE (from hash to hash)
    r.assertTrue(r.execute_command('COPY', 'hash3', 'hash2', 'REPLACE'))
    # Overwrite with REPLACE (from hash to json)
    r.assertTrue(r.execute_command('COPY', 'hash3', 'json2', 'REPLACE'))
    # Check new values
    r.assertEqual(r.execute_command('HGETALL', 'hash2'), new_values)
    r.assertEqual(r.execute_command('HGETALL', 'json2'), new_values)

    ### Copy json to an existing key
    r.assertOk(r.execute_command('JSON.SET', 'json3', '$', json.dumps(new_values)))
    # Do not overwrite without REPLACE (from json to json)
    r.assertFalse(r.execute_command('COPY', 'json3', 'json2'))
    # Do not overwrite without REPLACE (from json to hash)
    r.assertFalse(r.execute_command('COPY', 'json3', 'hash2'))
    # Overwrite with REPLACE (from json to json)
    r.assertTrue(r.execute_command('COPY', 'json3', 'json2', 'REPLACE'))
    # Overwrite with REPLACE (from json to hash)
    r.assertTrue(r.execute_command('COPY', 'json3', 'hash2', 'REPLACE'))
    # Check new values
    res = r.execute_command('JSON.GET', 'json2', '$')
    r.assertEqual(json.loads(res), [new_values])
    res = r.execute_command('JSON.GET', 'hash2', '$')
    r.assertEqual(json.loads(res), [new_values])

def nest_object(depth, max_name_len, leaf_key, leaf_val):
    """ Return a string of a Python object with `depth` nesting level, such as {"a":{"b":{"c":{"leaf":42}}}} """

    res = {}
    cur = res
    for i in range(1, depth - 1):
        name = ''.join([chr(random.randint(ord('a'), ord('z')))
                       for _ in range(0, random.randint(1, max_name_len))])
        cur[name] = {}
        cur = cur[name]
    cur[leaf_key] = leaf_val
    return json.dumps(res)

def testNesting(env):
    """ Test JSONPath Object nesting depth """
    r = env

    # Max nesting level for a single JSON value
    depth = 128
    doc = nest_object(depth, 5, "__leaf", 42)
    r.assertOk(r.execute_command('JSON.SET', 'test', '$', doc))
    res = r.execute_command('JSON.GET', 'test', '$..__leaf')
    r.assertEqual(res, '[42]')

    # Max nesting level for a single JSON value cannot be exceeded
    depth = 129
    doc = nest_object(depth, 5, "__leaf", 42)
    r.expect('JSON.SET', 'test', '$', doc).raiseError().contains("recursion limit exceeded")


def testEscape(env):
    # Test json escape characters

    r = env

    # Escaped control characters \b, \f, \n, \r, \t \/, \\
    r.expect('JSON.SET', 'doc', '$', r'{"val": "escaped control here:\b \f \n \r \t \/ \\"}').ok()
    r.expect('JSON.GET', 'doc', '$.val').equal(r'["escaped control here:\b \f \n \r \t / \\"]')

    # Escaped quotes
    r.expect('JSON.SET', 'doc', '$', '{"val": "escaped quote here:\\""}').ok()
    r.expect('JSON.GET', 'doc', '$.val').equal('["escaped quote here:\\""]')

    # Escaped unicode
    r.expect('JSON.SET', 'doc', '$', '{"val": "escaped unicode here:\u2B50"}').ok()
    r.expect('JSON.GET', 'doc', '$.val').equal('["escaped unicode here:⭐"]')

def testFilter(env):
    # Test JSONPath filter
    r = env

    doc = {
        "arr": ["kaboom", "kafoosh", "four", "bar", 7.0, "foolish", ["food", "foo", "FoO", "fight"], -9, {"in" : "fooctious"}, "ffool", "(?i)^[f][o][o]$", False, None],
        "pat_regex": ".*foo",
        "pat_plain": "(?i)^[f][o][o]$",
        "pat_bad": "[f.*",
        "pat_not_str1": 42,
        "pat_not_str2": None,
        "pat_not_str3": True,
        "pat_not_str4": {"p":".*foo"},
        "pat_not_str5": [".*foo"],
    }
    r.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()

    # regex match using a static regex pattern
    r.expect('JSON.GET', 'doc', '$.arr[?(@ =~ ".*foo")]').equal('["kafoosh","foolish","ffool"]')

    # regex match using a field
    r.expect('JSON.GET', 'doc', '$.arr[?(@ =~ $.pat_regex)]').equal('["kafoosh","foolish","ffool"]')

    # regex case-insensitive match using a field (notice the `.*` before the filter)
    r.expect('JSON.GET', 'doc', '$.arr.*[?(@ =~ $.pat_plain)]').equal('["foo","FoO"]')

    # regex match using field after being modified
    r.expect('JSON.SET', 'doc', '$.pat_regex', '"k.*foo"').ok()
    r.expect('JSON.GET', 'doc', '$.arr[?(@ =~ $.pat_regex)]').equal('["kafoosh"]')

    # regex mismatch (illegal pattern)
    r.expect('JSON.GET', 'doc', '$.arr[?(@ == $.pat_bad)]').equal('[]')
    r.expect('JSON.GET', 'doc', '$.arr[?(@ == $.pat_bad || @>4.5)]').equal('[7.0]')

    # regex mismatch (missing pattern)
    r.expect('JSON.GET', 'doc', '$.arr[?(@ =~ $.pat_missing)]').equal('[]')

    # regex mismatch (not a string pattern)
    for i in range(1, 6):
        r.expect('JSON.GET', 'doc', '$.arr[?(@ =~ $.pat_not_str{})]'.format(i)).equal('[]')

    # plain string match
    r.expect('JSON.GET', 'doc', '$.arr[?(@ == $.pat_plain)]').equal('["(?i)^[f][o][o]$"]')

def testFilterExpression(env):
    # Test JSONPath filter with 3 or more operands
    r = env
    doc = [
        {"foo":1, "bar":2, "baz": 3, "quux": 4},
        {"foo":2, "bar":4, "baz": 6, "quux": 9},
        {"foo":2, "bar":3, "baz": 6, "quux": 10}
    ]
    r.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()
    res = r.execute_command('JSON.GET', 'doc', '$[?(@.foo>1 && @.quux>8 && @.bar>3 && @.baz>4)]')
    r.assertEqual(json.loads(res), [doc[1]])

def testFilterPrecedence(env):
    # Test JSONPath filter precedence (&& precedes ||)
    r = env
    doc = [{"t": True, "f": False, "one": 1},{"t": True, "f": False, "one": 2}]
    r.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()
    res = r.execute_command('JSON.GET', 'doc', '$[?(@.f==true || @.one==1 && @.t==true)]')
    r.assertEqual(json.loads(res), [doc[0]])
    r.expect('JSON.GET', 'doc', '$[?(@.f==true || @.one==1 && @.t==false)]').equal('[]')

def testFilterStructuredLiterals(env):
    # Test array/object literals as filter operands (#949)
    r = env
    doc = {
        "arrs": [[1], [2], [1, 2], [1, [2]]],
        "objs": [{"x": 1}, {"x": 2}, {"y": 1}]
    }
    r.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()
    # Array literal equality (right- and left-hand side)
    r.expect('JSON.GET', 'doc', '$.arrs[?(@ == [1])]').equal('[[1]]')
    r.expect('JSON.GET', 'doc', '$.arrs[?([1] == @)]').equal('[[1]]')
    # Nested array literal
    r.expect('JSON.GET', 'doc', '$.arrs[?(@ == [1,[2]])]').equal('[[1,[2]]]')
    # Inequality
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'doc', '$.arrs[?(@ != [1])]')),
                  [[2], [1, 2], [1, [2]]])
    # Object literal equality
    r.expect('JSON.GET', 'doc', '$.objs[?(@ == {"x":1})]').equal('[{"x":1}]')
    # Ordering against a structured literal is not comparable -> no match
    r.expect('JSON.GET', 'doc', '$.arrs[?(@ > [1])]').equal('[]')

def testFilterNegation(env):
    # Test logical negation `!` in filter expressions
    r = env
    doc = [{"a": 1, "b": 1}, {"b": 2}, {"a": 1}, {"c": 3}]
    r.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()
    # Existence negation
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'doc', '$[?!@.a]')),
                  [{"b": 2}, {"c": 3}])
    # Double negation -> existence
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'doc', '$[?!!@.a]')),
                  [{"a": 1, "b": 1}, {"a": 1}])
    # Negated comparison (parenthesized and bare)
    r.expect('JSON.GET', 'doc', '$[?!(@.a==1)]').equal('[{"b":2},{"c":3}]')
    r.expect('JSON.GET', 'doc', '$[?!@.a==1]').equal('[{"b":2},{"c":3}]')
    # Precedence: !@.a && @.b  ==>  (!@.a) && @.b
    r.expect('JSON.GET', 'doc', '$[?!@.a && @.b]').equal('[{"b":2}]')
    # !(@.a || @.b)
    r.expect('JSON.GET', 'doc', '$[?!(@.a || @.b)]').equal('[{"c":3}]')

def testFilterSingularOperands(env):
    # Reusing a direct field/integer comparison must preserve selection and
    # compose with general predicates such as a root-relative operand.
    r = env
    doc = {
        "t": 2, "on": True,
        "rows": [
            {"id": 0, "k": 1, "name": "ab", "f": 1.5, "n": None, "s": "a\"b", "v": [1, 2], "x": 1},
            {"id": 1, "k": 2, "name": "cd", "f": 2.5, "v": {"0": 1}, "y": 1, "d": {"x": 2}},
            {"id": 2, "k": 3, "name": "ab", "n": 0, "s": "ab", "v": [3]},
        ],
        "one": [{"id": 0, "k": 1}],
    }
    r.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()
    cases = [
        ('@["name"] == "ab"', [0, 2]),
        ("@['x','y']", [0, 1]),
        ('@.v[0] == 1', [0]),
        ('@.v[-1] == 3', [2]),
        ('@.v[-1] == 2', [0]),
        ('@.v[0,1]', [0, 2]),
        ('@..x', [0, 1]),
        ('@.f == 1.5', [0]),
        ('@.n == null', [0]),
        ('@.s == "a\\"b"', [0]),
        ('@.k <= 2', [0, 1]),
        ('@.k != 2', [0, 2]),
        ('@.s =~ "^a"', [0, 2]),
        ('!(@.k == $.t)', [0, 2]),
        ('@.k >= 2 && !@.n || @.k < 2', [0, 1]),
        ('@.k > 2', [2]),
        ('@.k + 1 == 2', [0]),
        ('@.k * 2 == 4', [1]),
        ('-@.k == -3', [2]),
        ('(@.k == 1 || @.k == 3) && @.name == "ab"', [0, 2]),
        ('true', [0, 1, 2]),
        ('false', []),
    ]
    for filt, ids in cases:
        for path in ['$.rows[?{}].id'.format(filt),
                     '$.rows[?({}) && $.on].id'.format(filt),
                     '$.rows[?!$.missing && ({})].id'.format(filt)]:
            r.assertEqual(json.loads(r.execute_command('JSON.GET', 'doc', path)), ids, message=path)
    # A single candidate is evaluated directly.
    r.expect('JSON.GET', 'doc', '$.one[?@.k == 1].id').equal('[0]')
    r.expect('JSON.GET', 'doc', '$.one[?@.k == 2].id').equal('[]')
    # Commands that track the matched paths.
    r.expect('JSON.NUMINCRBY', 'doc', '$.rows[?@.k > 2].k', 1).equal('[4]')
    r.expect('JSON.NUMINCRBY', 'doc', '$.rows[?@.k > $.t].k', -1).equal('[3]')

def testStaticPathEdgeCases(env):
    # Overflowing indexes saturate, as in the full path parser.
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps({"arr": [1, 2], "a": 1, " a": 2})).ok()
    r.expect('JSON.GET', 'doc', '$.arr[99999999999999999999]').equal('[]')
    r.expect('JSON.GET', 'doc', '$.arr[-99999999999999999999]').equal('[1]')
    # Quoted keys preserve the space after the opening quote.
    r.expect('JSON.GET', 'doc', '$[" a"]').equal('[2]')
    r.expect('JSON.GET', 'doc', "$[' a']").equal('[2]')

def testRepeatedFilterPathsAcrossEviction(env):
    # Revisit early paths after admitting more distinct paths than the thread cache holds.
    rows = [{"id": i, "value": f"v{i}"} for i in range(70)]
    env.expect('JSON.SET', 'doc', '$', json.dumps({"rows": rows})).ok()
    for i in [*range(len(rows)), 0, len(rows) - 1, len(rows)]:
        path = f'$.rows[?(@.id == {i})].value'
        expected = [rows[i]["value"]] if i < len(rows) else []
        for _ in range(3):
            env.assertEqual(json.loads(env.cmd('JSON.GET', 'doc', path)), expected)
            env.expect('JSON.COUNT', 'doc', path).equal(len(expected))


def testRepeatedPathsOnArrayRangesAndMissingKeys(env):
    env.expect('JSON.SET', 'doc', '$', '{"rows":[{"n":1},{"n":2},{"n":3}]}').ok()
    for path, expected in [
        ('$.rows[:2].n', [1, 2]),
        ('$.rows[1:].n', [2, 3]),
        ('$.rows[::2].n', [1, 3]),
        ('$.rows[?(!(@.n <= -1) && @.n < +3)].n', [1, 2]),
    ]:
        for _ in range(3):
            env.assertEqual(json.loads(env.cmd('JSON.GET', 'doc', path)), expected)

    # A cached miss can gain a match on the next write. The explicit whitespace takes
    # these single-target paths through the parser instead of the static scanner.
    for path in ('$.rows[ 0 ].added', '$.rows[ 1 ]["added"]'):
        for _ in range(3):
            env.expect('JSON.COUNT', 'doc', path).equal(0)
        env.expect('JSON.SET', 'doc', path, '7').ok()
        env.expect('JSON.GET', 'doc', path).equal('[7]')
    out_of_range = '$.rows[ 9 ]'
    for _ in range(3):
        env.expect('JSON.COUNT', 'doc', out_of_range).equal(0)
    env.expect('JSON.SET', 'doc', out_of_range, '0').raiseError().contains('index out of range')


def _two_phase_then_one_walk(env, doc, cmd, path, *args):
    # The first evaluation of a dynamic path runs the two-phase command (find the
    # paths, then apply each from the root); the path cache admits the path on its
    # second evaluation, and a path whose matches sit at one depth is then applied in
    # one walk. Run the command on two copies of `doc` and require the same reply and
    # the same document. A static path, or one evaluated earlier, takes the same form
    # on both copies.
    keys = ('{ow}first', '{ow}second')
    replies = []
    for key in keys:
        env.cmd('JSON.SET', key, '$', json.dumps(doc))
        try:
            replies.append(env.cmd(cmd, key, path, *args))
        except redis.exceptions.ResponseError as e:
            replies.append(('error', str(e)))
    message = '{} {} {}'.format(cmd, path, args)
    env.assertEqual(replies[0], replies[1], message=message)
    env.assertEqual(env.cmd('JSON.GET', keys[0], '$'), env.cmd('JSON.GET', keys[1], '$'),
                    message=message)
    return replies[1]


def testMultiTargetWritesInOneWalk(env):
    doc = {
        "a": {"b": True, "n": 1, "s": "x", "z": 0, "e": [], "arr": [1, 2, 3], "o": {"k": 1}},
        "b": {"b": False, "n": 2.5, "s": "y", "z": 0.0, "e": {}, "arr": [{"x": 1}, "y", None], "o": {}},
        "c": 7,
        "a,b": {"b": True},
        "flags": [True, False, True],
        "ints": [1, 2, 3],
        "mixed": [1, "s", [1, 2], {"x": [3]}, True, None],
        "nested": [[1, 2], ["x", 3, 4], []],
        "objs": [{"x": [1, 2]}, {"x": [3]}, {"y": 1}],
        "typed": {
            "u8": [200, 201, 202], "u16": [40000, 40001], "u32": [3000000000, 3000000001],
            "u64": [10000000000000000000, 10000000000000000001],
            "i8": [1, -1], "i16": [30000, -30000], "i32": [2000000000, -2000000000],
            "i64": [5000000000, -5000000000],
        },
        "floats": {"f16": [1.5, 2.5], "bf16": [65536.0, 131072.0], "f32": [1e10, 2e10], "f64": [0.1, 0.2]},
    }
    run = lambda cmd, path, *args: _two_phase_then_one_walk(env, doc, cmd, path, *args)

    # JSON.TOGGLE: members, unions, wildcards, indexes and slices, matches that are not
    # booleans (typed-array elements included) and indexes past the end.
    env.assertEqual(run('JSON.TOGGLE', '$.*.b'), [0, 1, 0])
    env.assertEqual(run('JSON.TOGGLE', '$.flags[*]'), [0, 1, 0])
    run('JSON.TOGGLE', '$.flags[0,2,-1,9]')
    run('JSON.TOGGLE', '$.flags[1:]')
    run('JSON.TOGGLE', '$.flags[::2]')
    env.assertEqual(run('JSON.TOGGLE', "$['a','a,b','missing'].b"), [0, 0])
    run('JSON.TOGGLE', '$.ints[*]')
    run('JSON.TOGGLE', '$.mixed[*]')
    run('JSON.TOGGLE', '$.*.*')
    run('JSON.TOGGLE', '$.nested[5,0][0]')
    run('JSON.TOGGLE', '$.objs[*].x[0]')
    run('JSON.TOGGLE', '$.c[0]')
    run('JSON.TOGGLE', '$.objs[9].x')
    run('JSON.TOGGLE', '$.a.arr[0].x')
    run('JSON.TOGGLE', '$.nested[1][*]')
    run('JSON.TOGGLE', "$.*['b','x']")
    run('JSON.TOGGLE', '$.*[0,1]')
    run('JSON.TOGGLE', '$.*[0:1]')
    # The legacy form replies with the last match's new value.
    env.assertEqual(run('JSON.TOGGLE', '.*.b'), 'false')
    run('JSON.TOGGLE', '.flags[*]')
    run('JSON.TOGGLE', '..b')
    run('JSON.TOGGLE', '.*.missing')

    # JSON.CLEAR: containers, numbers, values with nothing to clear, typed-array elements
    # and unions, which can select one position twice.
    env.assertEqual(run('JSON.CLEAR', '$.*'), 11)
    run('JSON.CLEAR', '$.a.*')
    run('JSON.CLEAR', '$.b.*')
    run('JSON.CLEAR', '$.ints[*]')
    run('JSON.CLEAR', '$.nested[*]')
    run('JSON.CLEAR', '$.nested[0:2]')
    run('JSON.CLEAR', '$.objs[*].x')
    for typed in ('u8', 'u16', 'u32', 'u64', 'i8', 'i16', 'i32', 'i64'):
        run('JSON.CLEAR', '$.typed.{}[*]'.format(typed))
    for typed in ('f16', 'bf16', 'f32', 'f64'):
        run('JSON.CLEAR', '$.floats.{}[*]'.format(typed))
    # A position a union selects twice is cleared, and counted, once.
    env.assertEqual(run('JSON.CLEAR', "$['a','b','a']"), 2)
    run('JSON.CLEAR', '$.nested[0,0,1]')
    # A typed-array element CLEAR takes is an error that stops the command; the
    # cached form must stop where the first evaluation does, with the same partial
    # result (here the heterogeneous array, cleared before the typed one is reached).
    for path in ('$.mt[*][*]', '$.mt[0,1][*]', '$.mt[0:2][-1]'):
        _two_phase_then_one_walk(env, {"mt": [[1, 2], [[3]]]}, 'JSON.CLEAR', path)

    # JSON.ARRINSERT: every array is checked before any changes.
    env.assertEqual(run('JSON.ARRINSERT', '$.nested[*]', 0, '9'), [3, 4, 1])
    run('JSON.ARRINSERT', '$.nested[*]', 1, '"v"')
    run('JSON.ARRINSERT', '$.nested[0:2]', -1, '{"k":[1]}', 'null')
    run('JSON.ARRINSERT', '$.*', 1, '1')
    run('JSON.ARRINSERT', '$.ints[*]', 0, '1')
    run('JSON.ARRINSERT', '$.mixed[*]', 0, '1')
    run('JSON.ARRINSERT', '$.objs[*].x', 1, '0')
    run('JSON.ARRINSERT', '$.typed.*', 1, '200')
    run('JSON.ARRINSERT', '$.floats.*', 1, '65536.0')
    run('JSON.ARRINSERT', '$.floats.*', 1, '1.5')
    run('JSON.ARRINSERT', '$.objs[*].x', 1, '[' * 200 + ']' * 200)
    # A union that selects one array twice inserts into it twice, as two-phase does.
    env.assertEqual(run('JSON.ARRINSERT', '$.nested[0,0]', 0, '9'), [3, 4])
    run('JSON.ARRINSERT', '$.nested[0,-3]', 1, '"v"')

    # JSON.ARRPOP: empty arrays, matches that are not arrays, indexes in and past range.
    run('JSON.ARRPOP', '$.nested[*]')
    run('JSON.ARRPOP', '$.nested[*]', 0)
    run('JSON.ARRPOP', '$.nested[*]', 99)
    run('JSON.ARRPOP', '$.ints[*]')
    run('JSON.ARRPOP', '$.mixed[*]', -1)
    run('JSON.ARRPOP', "$['nested','objs','c']")
    run('JSON.ARRPOP', '$.typed.*', 1)
    run('JSON.ARRPOP', '$.objs[0].x')
    # A union that selects one array twice pops from it twice.
    env.assertEqual(run('JSON.ARRPOP', '$.nested[0,0]'), ['2', '1'])
    run('JSON.ARRPOP', '$.nested[0,-3]', 0)

    # JSON.ARRTRIM on every typed-array element type.
    run('JSON.ARRTRIM', '$.nested[*]', 0, 0)
    run('JSON.ARRTRIM', '$.typed.*', 1, -1)
    run('JSON.ARRTRIM', '$.floats.*', 1, 1)
    run('JSON.ARRTRIM', '$.ints[*]', 0, 1)
    run('JSON.ARRTRIM', '$.*', 0, -1)
    run('JSON.ARRTRIM', '$.objs[*].x', 5, 9)
    # A union that selects one array twice trims it twice.
    env.assertEqual(run('JSON.ARRTRIM', "$['nested','nested']", 1, 2), [2, 1])
    run('JSON.ARRTRIM', '$.nested[1,1]', 1, 2)

    # JSON.STRAPPEND, JSON.ARRAPPEND and JSON.NUMINCRBY, including a bad operand.
    env.assertEqual(run('JSON.STRAPPEND', '$.*.s', '"z"'), [2, 2])
    run('JSON.STRAPPEND', '$.a.*', '"z"')
    run('JSON.STRAPPEND', '$.*.s', '1')
    run('JSON.STRAPPEND', '$.ints[*]', '"z"')
    run('JSON.ARRAPPEND', '$.a.*', '1')
    run('JSON.ARRAPPEND', '$.ints[*]', '1')
    run('JSON.NUMINCRBY', '$.a.*', 1)
    env.assertEqual(json.loads(run('JSON.NUMINCRBY', '$.*.n', 2)), [3, 4.5])
    run('JSON.NUMINCRBY', '$.*.n', '"x"')


def testRepeatedMultiTargetWritesMatchFirstEvaluation(env):
    # Once a multi-target path is cached, STRAPPEND/ARRAPPEND/NUM*BY mutate each match
    # where one walk finds it. Each reply and resulting document must equal the first
    # (uncached) evaluation's; the reference spells the path with a fresh amount of
    # whitespace so it is never seen twice and never cached.
    doc = {
        "s": "str", "n": 3,
        "items": [{"name": "a", "qty": 2, "extra": [1]},
                  {"name": "b", "qty": 2.5, "extra": "e"},
                  {"qty": 4, "extra": [2, 3]}],
        "o": {"x": "x1", "y": [1], "z": 5},
        "p": {"x": [0]},
        "m": [[1, "s", [0]], [2.5, "t"], "u"],
        "t": [1, 2, 3, 4],
    }
    paths = [
        '$.items[*].name', '$.items[0,1,5].name', '$.items[1:].extra', '$.items[::2].qty',
        '$.items[*][*]', '$.items[-1,0].extra', '$["o","p"].x', '$["o","q","p"].x',
        '$.o["x","y","z"]', '$.m[*][0]', '$.m[*][0,1]', '$.m[0:2][-1]', '$.m[0,1][*]',
        '$.m[*][*][*]', '$[*].x', '$[*][*]', '$.t[*]', '$.t[0,2,9]', '$.t[1:3]',
        '$.s[*]', '$.items[*].missing.x',
    ]
    commands = [
        ('JSON.STRAPPEND', '"-x"'),
        ('JSON.ARRAPPEND', '"z"', '7'),
        ('JSON.NUMMULTBY', '2'),
        ('JSON.NUMINCRBY', '1'),
        ('JSON.STRAPPEND', '5'),
        ('JSON.NUMMULTBY', '"a"'),
    ]

    def run(key, cmd, path):
        env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
        try:
            reply = env.cmd(cmd[0], key, path, *cmd[1:])
        except Exception as e:
            reply = 'error: ' + str(e)
        return reply, env.cmd('JSON.GET', key, '$')

    pad = 0
    for path in paths:
        for cmd in commands:
            pad += 1
            spelled = path.replace('[', '[' + ' ' * pad, 1)
            expected = run('first', cmd, spelled)
            for _ in range(3):
                run('warm', cmd, path)
            got = run('cached', cmd, path)
            env.assertEqual(got, expected, message=f'{cmd[0]} {path} {cmd[1:]}')


def testMultiTargetWritesPastTypedArrayElementsKeepStorage(env):
    # A numeric array is stored packed (typed). A path that continues past one of its
    # elements selects nothing, and the write must leave the array packed: the one-walk
    # form must not convert it to an array of values on the way. JSON.DEBUG MEMORY tells
    # the two apart (a packed [1,2,3] is smaller than the same array of values).
    doc = {"t": [1, 2, 3], "f": [1.5, -2.5], "n": [[1, 2], [3, 4]], "h": [1, "s", [5, 6]]}
    packed = ['$.t', '$.f', '$.n[*]', '$.h[2]']
    paths = [
        '$.t[*].x', '$.t[0].x', '$.t[0,1].x', '$.t[0:2].x', '$.t[-1][0]', '$.t[*][*]',
        '$.f[*][0]', '$.n[*][*].x', '$.n[0][1].x', '$.n[*][0,1][*]', '$.h[*][*].x',
        '$.h[2][::1].x', '$[*][*].x',
    ]
    commands = [
        ('JSON.STRAPPEND', '"-x"'),
        ('JSON.ARRAPPEND', '7'),
        ('JSON.NUMMULTBY', '2'),
        ('JSON.NUMINCRBY', '1'),
        ('JSON.TOGGLE',),
        ('JSON.CLEAR',),
        ('JSON.ARRINSERT', '0', '9'),
        ('JSON.ARRPOP',),
        ('JSON.ARRPOP', '0'),
        ('JSON.ARRTRIM', '0', '1'),
    ]

    def memory(key):
        return [env.cmd('JSON.DEBUG', 'MEMORY', key, path) for path in packed]

    env.expect('JSON.SET', 'fresh', '$', json.dumps(doc)).ok()
    fresh = (env.cmd('JSON.GET', 'fresh', '$'), memory('fresh'))

    def run(key, cmd, path):
        env.expect('JSON.SET', key, '$', json.dumps(doc)).ok()
        reply = env.cmd(cmd[0], key, path, *cmd[1:])
        return reply, env.cmd('JSON.GET', key, '$'), memory(key)

    pad = 0
    for path in paths:
        for cmd in commands:
            pad += 1
            spelled = path.replace('[', '[' + ' ' * pad, 1)
            expected = run('first', cmd, spelled)
            env.assertEqual(expected[1:], fresh, message=f'first {cmd[0]} {path}')
            for _ in range(3):
                run('warm', cmd, path)
            got = run('cached', cmd, path)
            env.assertEqual(got, expected, message=f'{cmd[0]} {path}')


def testFilterFunctions(env):
    # Test RFC 9535 filter functions: length, count, value, match, search
    r = env
    # length: array elements / string chars / object members
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [[1, 2, 3], [1], "abcd", "x"]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?length(@) > 2]').equal('[[1,2,3],"abcd"]')
    r.expect('JSON.SET', 'doc', '$', json.dumps([{"a": 1, "b": 2}, {"a": 1}])).ok()
    r.expect('JSON.GET', 'doc', '$[?length(@) == 2]').equal('[{"a":1,"b":2}]')
    # count: number of nodes selected by a query
    r.expect('JSON.SET', 'doc', '$', json.dumps([{"a": 1, "b": 2, "c": 3}, {"a": 1}])).ok()
    r.expect('JSON.GET', 'doc', '$[?count(@.*) == 3]').equal('[{"a":1,"b":2,"c":3}]')
    # value: value of a single-node query
    r.expect('JSON.SET', 'doc', '$', json.dumps([{"a": 1}, {"a": 2}])).ok()
    r.expect('JSON.GET', 'doc', '$[?value(@.a) == 1]').equal('[{"a":1}]')
    # match (anchored / full) vs search (substring)
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": ["abc", "xabc", "a", "b"]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?match(@, "a.*")]').equal('["abc","a"]')
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": ["abc", "xyz", "b"]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?search(@, "b")]').equal('["abc","b"]')

def testFilterNumericStringFunctions(env):
    # Test ceiling / floor / abs / concat
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [2.1, 3.9, 1.0]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?ceiling(@) == 3]').equal('[2.1]')
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [2.1, 2.9, 3.5]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?floor(@) == 2]').equal('[2.1,2.9]')
    # abs: integer stays integer, float stays float
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [{"n": -5}, {"n": 5}, {"n": -3}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?abs(@.n) == 5]').equal('[{"n":-5},{"n":5}]')
    # concat: string concatenation; non-string arg -> no match
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [{"x": "a", "y": "b"}, {"x": "a", "y": "c"}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?concat(@.x, @.y) == "ab"]').equal('[{"x":"a","y":"b"}]')

def testFilterArrayFunctions(env):
    # Test min / max / avg / sum / stddev / first / last / index
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [{"n": [3, 1, 2]}, {"n": [5, 6]}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?sum(@.n) == 6]').equal('[{"n":[3,1,2]}]')
    r.expect('JSON.GET', 'doc', '$.a[?min(@.n) == 1]').equal('[{"n":[3,1,2]}]')
    r.expect('JSON.GET', 'doc', '$.a[?max(@.n) == 3]').equal('[{"n":[3,1,2]}]')
    r.expect('JSON.GET', 'doc', '$.a[?avg(@.n) == 2]').equal('[{"n":[3,1,2]}]')
    # population stddev of [2,4,4,4,5,5,7,9] is 2.0
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [{"n": [2, 4, 4, 4, 5, 5, 7, 9]}, {"n": [1, 2]}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?stddev(@.n) == 2.0]').equal('[{"n":[2,4,4,4,5,5,7,9]}]')
    # a non-numeric element yields Nothing -> no match
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [{"n": [1, "x"]}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?sum(@.n) == 3]').equal('[]')
    # first / last / index (negative offset counts from the end)
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [{"n": [1, 2]}, {"n": [9, 8]}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?first(@.n) == 1]').equal('[{"n":[1,2]}]')
    r.expect('JSON.GET', 'doc', '$.a[?last(@.n) == 8]').equal('[{"n":[9,8]}]')
    r.expect('JSON.GET', 'doc', '$.a[?index(@.n, -1) == 2]').equal('[{"n":[1,2]}]')

def testFilterMembership(env):
    # Test set-membership operators: in / nin
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [1, 2, 3, 4], "allow": [2, 3]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ in [2,4]]').equal('[2,4]')
    r.expect('JSON.GET', 'doc', '$.a[?@ nin [2,4]]').equal('[1,3]')
    # RHS is a path to an array
    r.expect('JSON.GET', 'doc', '$.a[?@ in $.allow]').equal('[2,3]')
    # Structured (deep) membership
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [[1], [2], [3]]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ in [[1],[2]]]').equal('[[1],[2]]')
    # literal/value LHS against a path array
    r.expect('JSON.SET', 'doc', '$', json.dumps({"items": [{"vals": [1, 2, [4]]}, {"vals": [1, 2]}]})).ok()
    r.expect('JSON.GET', 'doc', '$.items[?[4] in @.vals]').equal('[{"vals":[1,2,[4]]}]')
    r.expect('JSON.SET', 'doc', '$', json.dumps({"items": [{"val": 2, "vals": [1, 2, 3]}, {"val": 9, "vals": [1, 2, 3]}]})).ok()
    r.expect('JSON.GET', 'doc', '$.items[?@.val in @.vals]').equal('[{"val":2,"vals":[1,2,3]}]')
    # numbers coerce int/float, aligned with `==`
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [1.0, 2.0, 3.0]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ in [1,2]]').equal('[1.0,2.0]')

def testFilterSetRelations(env):
    # Test set-relation operators: subsetof / anyof / noneof
    r = env
    # subsetof: every element present; empty array is always a subset
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [[1, 2], [1, 5], []]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ subsetof [1,2,3]]').equal('[[1,2],[]]')
    # subsetof with a path-array RHS
    r.expect('JSON.SET', 'doc', '$', json.dumps({"items": [{"val": [1, 2], "vals": [1, 2, 3]}, {"val": [1, 9], "vals": [1, 2, 3]}]})).ok()
    r.expect('JSON.GET', 'doc', '$.items[?@.val subsetof @.vals]').equal('[{"val":[1,2],"vals":[1,2,3]}]')
    # anyof: non-empty intersection; empty array has none
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [[1, 9], [8, 9], []]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ anyof [1,2,3]]').equal('[[1,9]]')
    # noneof: empty intersection; empty array trivially matches
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [[4, 5], [1, 9], []]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ noneof [1,2,3]]').equal('[[4,5],[]]')

def testFilterSizeEmpty(env):
    # Test size/sizeof and empty operators (arrays, objects, and strings)
    r = env
    # sizeof: array element count
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [[4, 5], [1], [7, 8, 9]]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ sizeof 2]').equal('[[4,5]]')
    # `size` is an alias for `sizeof`
    r.expect('JSON.GET', 'doc', '$.a[?@ size 2]').equal('[[4,5]]')
    # sizeof: string char count
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": ["ab", "abc", "xy"]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ sizeof 2]').equal('["ab","xy"]')
    # sizeof: object member count
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [{"x": 1, "y": 2}, {"x": 1}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ sizeof 2]').equal('[{"x":1,"y":2}]')
    # empty true -> empty array/object/string; empty false -> non-empty
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": [[], [1], "", [2, 3], {}, {"k": 1}]})).ok()
    r.expect('JSON.GET', 'doc', '$.a[?@ empty true]').equal('[[],"",{}]')
    r.expect('JSON.GET', 'doc', '$.a[?@ empty false]').equal('[[1],[2,3],{"k":1}]')

def testFilterArithmetic(env):
    # Test arithmetic operators in filters: + - * / % and unary, with precedence
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps([{"a": 2, "b": 3}, {"a": 5, "b": 2}])).ok()
    r.expect('JSON.GET', 'doc', '$[?@.a + 1 == 3]').equal('[{"a":2,"b":3}]')
    r.expect('JSON.GET', 'doc', '$[?@.a - 1 == 4]').equal('[{"a":5,"b":2}]')
    # * binds tighter than +
    r.expect('JSON.GET', 'doc', '$[?@.a + @.b * 2 == 8]').equal('[{"a":2,"b":3}]')
    # parentheses override precedence
    r.expect('JSON.GET', 'doc', '$[?(@.a + @.b) * 2 == 10]').equal('[{"a":2,"b":3}]')
    # division is float; modulo; unary minus
    r.expect('JSON.SET', 'doc', '$', json.dumps([{"a": 8}, {"a": 3}])).ok()
    r.expect('JSON.GET', 'doc', '$[?@.a / 2 == 4]').equal('[{"a":8}]')
    r.expect('JSON.GET', 'doc', '$[?@.a % 2 == 0]').equal('[{"a":8}]')
    r.expect('JSON.GET', 'doc', '$[?-@.a == -3]').equal('[{"a":3}]')
    # division by zero -> no match
    r.expect('JSON.GET', 'doc', '$[?@.a / 0 == 0]').equal('[]')

def testProjection(env):
    # Top-level projection: JSON.GET computes a value rather than only selecting nodes.
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps(
        {"a": 2, "b": 4, "arr": [1, 2, 3], "s": "hi", "nums": [3, 1, 2]})).ok()
    # arithmetic (spaces required between operands and operators)
    r.expect('JSON.GET', 'doc', '$.a + 1').equal('[3]')
    r.expect('JSON.GET', 'doc', '$.a * $.b').equal('[8]')
    r.expect('JSON.GET', 'doc', '($.a + $.b) / 2').equal('[3.0]')
    r.expect('JSON.GET', 'doc', '-$.a').equal('[-2]')
    # postfix / method functions ($.arr, with the dot — `$arr` is a legacy field access)
    r.expect('JSON.GET', 'doc', '$.arr.length()').equal('[3]')
    r.expect('JSON.GET', 'doc', '$.s.length()').equal('[2]')
    r.expect('JSON.GET', 'doc', '$.nums.min()').equal('[1.0]')
    r.expect('JSON.GET', 'doc', '$.arr.index(1)').equal('[2]')
    # prefix function form
    r.expect('JSON.GET', 'doc', 'length($.arr)').equal('[3]')
    # Nothing -> empty result (like a non-matching path)
    r.expect('JSON.GET', 'doc', '$.a / 0').equal('[]')
    r.expect('JSON.GET', 'doc', '$.s * 2').equal('[]')
    r.expect('JSON.GET', 'doc', '$.missing + 1').equal('[]')
    # `$.a+1` (no spaces) is still the field literally named "a+1", not arithmetic
    r.expect('JSON.SET', 'doc2', '$', json.dumps({"a+1": 7, "a": 2})).ok()
    r.expect('JSON.GET', 'doc2', '$.a+1').equal('[7]')
    # JSON.MGET projection behavior is covered in testProjectionMget (with cluster hash tags)

def testProjectionMget(env):
    # JSON.MGET evaluates a top-level projection independently per key.
    r = env
    r.expect('JSON.SET', 'doc1{t}', '$', json.dumps({"a": 2, "arr": [1, 2, 3]})).ok()
    r.expect('JSON.SET', 'doc2{t}', '$', json.dumps({"a": 10})).ok()
    r.expect('JSON.SET', 'doc3{t}', '$', json.dumps({"x": 1})).ok()
    # arithmetic projection: computed where `a` exists, Nothing ("[]") where it doesn't,
    # and nil for a missing key
    r.assertEqual(r.execute_command('JSON.MGET', 'doc1{t}', 'doc2{t}', 'doc3{t}', 'nokey{t}', '$.a + 1'),
                  ['[3]', '[11]', '[]', None])
    # method-form projection, per key (doc2 has no `arr` -> Nothing -> "[]")
    r.assertEqual(r.execute_command('JSON.MGET', 'doc1{t}', 'doc2{t}', '$.arr.length()'),
                  ['[3]', '[]'])
    # a malformed projection surfaces as nil per key (JSON.MGET maps a per-key path error
    # to nil rather than failing the whole request, unlike JSON.GET which errors)
    r.assertEqual(r.execute_command('JSON.MGET', 'doc1{t}', 'doc2{t}', '$.a +'), [None, None])
    r.expect('PING').equal(True)

def testProjectionRejectedByAllPathCommands(env):
    # A top-level projection (e.g. `$.a + 1`, `$.arr.length()`) addresses no document node.
    # Every path-taking command EXCEPT the value-returning reads (JSON.GET / JSON.MGET /
    # JSON.RESP) must reject it with a clean error (never mutate, never crash). The projection
    # form is varied (arithmetic, method, unary, prefix-function) so rejection is not tied to
    # one syntax.
    r = env
    doc = {"a": 2, "arr": [1, 2, 3], "s": "hi", "b": True}
    r.expect('JSON.SET', 'doc', '$', json.dumps(doc)).ok()
    p = '$.a + 1'  # representative projection path
    rejected = [
        # write / path-mutating commands
        ('JSON.SET', 'doc', p, '5'),
        ('JSON.DEL', 'doc', p),
        ('JSON.FORGET', 'doc', p),
        ('JSON.MSET', 'doc', p, '5'),
        ('JSON.MERGE', 'doc', p, '5'),
        ('JSON.CLEAR', 'doc', p),
        ('JSON.TOGGLE', 'doc', p),
        ('JSON.NUMINCRBY', 'doc', p, '1'),
        ('JSON.NUMMULTBY', 'doc', '$.arr.length()', '2'),
        ('JSON.NUMPOWBY', 'doc', p, '2'),
        ('JSON.STRAPPEND', 'doc', '-$.a', '"x"'),
        ('JSON.ARRAPPEND', 'doc', '$.a * 2', '1'),
        ('JSON.ARRINSERT', 'doc', p, '0', '1'),
        ('JSON.ARRPOP', 'doc', p),
        ('JSON.ARRTRIM', 'doc', p, '0', '1'),
        # node-based read commands (a projection has no node)
        ('JSON.TYPE', 'doc', p),
        ('JSON.STRLEN', 'doc', '$.s.length()'),
        ('JSON.OBJLEN', 'doc', p),
        ('JSON.OBJKEYS', 'doc', p),
        ('JSON.ARRLEN', 'doc', p),
        ('JSON.ARRINDEX', 'doc', p, '1'),
        ('JSON.DEBUG', 'MEMORY', 'doc', 'length($.arr)'),
    ]
    for cmd in rejected:
        r.expect(*cmd).raiseError()
    # document unchanged after all rejected commands; server healthy; GET projection still works
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'doc', '$')), [doc])
    r.expect('PING').equal(True)
    r.expect('JSON.GET', 'doc', p).equal('[3]')

def testProjectionResp(env):
    # JSON.RESP is a value-returning read command, so it evaluates a projection (like GET/MGET),
    # returning the computed value resp-encoded (or an empty reply for a Nothing projection).
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": 2, "arr": [1, 2, 3]})).ok()
    r.assertEqual(r.execute_command('JSON.RESP', 'doc', '$.a + 1'), [3])
    r.assertEqual(r.execute_command('JSON.RESP', 'doc', '$.arr.length()'), [3])
    # a Nothing projection -> empty reply
    r.assertEqual(r.execute_command('JSON.RESP', 'doc', '$.a / 0'), [])
    # non-scalar / float projection outputs are resp-encoded (not just integers)
    r.expect('JSON.SET', 'doc', '$',
             json.dumps({"arr": [1, 2, 3], "nums": [3, 1, 2], "obj": {"k": 1}})).ok()
    r.assertEqual(r.execute_command('JSON.RESP', 'doc', '$.nums.min()'), ['1'])       # float
    r.assertEqual(r.execute_command('JSON.RESP', 'doc', '$.arr.first()'), [1])
    r.assertEqual(r.execute_command('JSON.RESP', 'doc', 'value($.arr)'), [['[', 1, 2, 3]])  # array
    r.assertEqual(r.execute_command('JSON.RESP', 'doc', 'value($.obj)'), [['{', 'k', 1]])    # object


def testProjectionClassificationFixes(env):
    # Fixes to is_jsonpath classification, projection wrapping, arity, and the nesting guard.
    r = env
    r.expect('JSON.SET', 'd', '$',
             json.dumps({"arr": [1, 2, 3], "a": {"x": 1}, "b": {"x": 2}, "-$x": 111, "x": 5})).ok()
    # whitespace inside a projection is still classified as JSONPath (not a legacy field)
    r.expect('JSON.GET', 'd', 'length ( $.arr )').equal('[3]')
    r.expect('JSON.GET', 'd', '- $.a.x').equal('[-1]')
    # a legacy field literally named `-$x` is preserved (not reinterpreted as `-($.x)`)
    r.expect('JSON.GET', 'd', '-$x').equal('111')
    # a parenthesized multi-node path does not double-wrap (`($..x)` == `$..x`)
    r.assertEqual(sorted(json.loads(r.execute_command('JSON.GET', 'd', '($..x)'))), [1, 2, 5])
    r.assertEqual(sorted(json.loads(r.execute_command('JSON.GET', 'd', '$..x'))), [1, 2, 5])
    # method/function arity: extra args -> Nothing (not silently dropped)
    r.expect('JSON.GET', 'd', '$.arr.length()').equal('[3]')
    r.expect('JSON.GET', 'd', '$.arr.length(99)').equal('[]')
    r.expect('JSON.GET', 'd', '$.length($.arr)').equal('[]')
    # legacy-form projection is rejected by node commands (not a silent nil)
    r.expect('JSON.TYPE', 'd', 'x + 1').raiseError()
    r.expect('JSON.OBJLEN', 'd', 'x + 1').raiseError()
    r.expect('JSON.OBJKEYS', 'd', 'x + 1').raiseError()
    # pathological nesting -> clean error, server stays up (no stack-overflow abort)
    r.expect('JSON.GET', 'd', '(' * 5000 + '$.a' + ')' * 5000).raiseError()
    r.expect('PING').equal(True)

def testProjectionLegacyForm(env):
    # A legacy-form path can normalize to a projection (e.g. `a + 1` -> `$.a + 1`). The
    # value-returning reads (GET / MGET / RESP) compute it the same way for single- and
    # multi-path; mutating / node commands still reject it.
    r = env
    r.expect('JSON.SET', 'd', '$', json.dumps({"a": 2, "b": 4})).ok()
    # single-path GET now agrees with multi-path GET on the same expression
    r.expect('JSON.GET', 'd', 'a + 1').equal('[3]')
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'd', 'a + 1', 'b')),
                  {"a + 1": [3], "b": 4})
    r.assertEqual(r.execute_command('JSON.MGET', 'd', 'a + 1'), ['[3]'])
    r.assertEqual(r.execute_command('JSON.RESP', 'd', 'a + 1'), [3])
    # a mutating command still rejects a (legacy-normalized) projection, leaving the doc intact
    r.expect('JSON.SET', 'd', 'a + 1', '9').raiseError()
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'd', '$')), [{"a": 2, "b": 4}])
    # a legacy field with `+` but no surrounding spaces is still a plain field (not arithmetic)
    r.expect('JSON.SET', 'd2', '$', json.dumps({"a+1": 7})).ok()
    r.expect('JSON.GET', 'd2', 'a+1').equal('7')

def testProjectionEdgeCases(env):
    r = env
    r.expect('JSON.SET', 'doc', '$', json.dumps({"a": 2, "b": 4, "arr": [1, 2, 3], "big": 1e308})).ok()
    # malformed projection expressions -> clean error, must not crash the server
    for bad in ['$.a +', '$.arr.length(', '($.a', '$.a * * 2']:
        r.expect('JSON.GET', 'doc', bad).raiseError()
    r.expect('PING').equal(True)
    # overflow to a non-finite value -> Nothing (not null), like division by zero
    r.expect('JSON.GET', 'doc', '$.big * $.big').equal('[]')
    # unknown / type-mismatched method -> Nothing
    r.expect('JSON.GET', 'doc', '$.a.bogus()').equal('[]')
    r.expect('JSON.GET', 'doc', '$.a.length()').equal('[]')
    # multi-path: a projection and a plain path in one reply (compare order-independently)
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'doc', '$.a + 1', '$.b')),
                  {"$.a + 1": [3], "$.b": [4]})
    # multi-path with a projection that is Nothing -> [] for that path, not a whole-request error
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'doc', '$.a + 1', '$.nope.length()')),
                  {"$.a + 1": [3], "$.nope.length()": []})

def testGetKeysAndAppend(env):
    # `~` / keys() emit object member names; append(X) enriches the reply with X. Both are
    # read-only projections (no document mutation).
    r = env
    doc = {"obj": {"x": 1, "y": 2}, "books": [{"t": "a", "price": 30}, {"t": "b", "price": 5}]}
    r.expect('JSON.SET', 'd', '$', json.dumps(doc)).ok()
    # get-keys: `~`, its keys() alias, and the root `$~`
    r.expect('JSON.GET', 'd', '$.obj~').equal('["x","y"]')
    r.expect('JSON.GET', 'd', '$.obj.keys()').equal('["x","y"]')
    r.expect('JSON.GET', 'd', '$~').equal('["obj","books"]')
    # a non-object selects no keys
    r.expect('JSON.GET', 'd', '$.books~').equal('[]')
    # a single matched array is appended INTO: `$.arr.append(x)` -> [...arr, x]
    r.expect('JSON.SET', 'arrdoc', '$', json.dumps({"arr": [1, 2, 3]})).ok()
    r.expect('JSON.GET', 'arrdoc', '$.arr.append(9)').equal('[1,2,3,9]')
    r.expect('JSON.GET', 'arrdoc', '$.arr[*].append(9)').equal('[1,2,3,9]')
    # append(X) adds X as one extra element after the matched nodes
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'd', '$.books[?(@.price >= 10)].append({"t":"X"})')),
                  [{"t": "a", "price": 30}, {"t": "X"}])
    # no matched nodes -> just [X]
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'd', '$.books[?(@.price > 999)].append({"t":"X"})')),
                  [{"t": "X"}])
    # the document is NOT modified by append/keys
    r.assertEqual(json.loads(r.execute_command('JSON.GET', 'd', '$')), [doc])
    # JSON.MGET and JSON.RESP also evaluate the projection
    r.assertEqual(r.execute_command('JSON.MGET', 'd', '$.obj~'), ['["x","y"]'])
    r.assertEqual(r.execute_command('JSON.RESP', 'd', '$.obj~'), ['x', 'y'])
    # mutating / node commands reject these projections (read-only)
    r.expect('JSON.SET', 'd', '$.obj~', '5').raiseError()
    r.expect('JSON.DEL', 'd', '$.books[?(@.price>10)].append({})').raiseError()
    r.expect('JSON.TYPE', 'd', '$.obj.keys()').raiseError()
    # `~` reserved: a field literally named with `~` is reachable via bracket notation,
    # and the old dot form is now a parse error (documented breaking change).
    r.expect('JSON.SET', 'd2', '$', json.dumps({"a~b": 5})).ok()
    r.expect('JSON.GET', 'd2', '$["a~b"]').equal('[5]')
    r.expect('JSON.GET', 'd2', '$.a~b').raiseError()
    # `~` is terminal and attaches only to a bare term: `$.obj.keys()~` is a parse error
    r.expect('JSON.GET', 'd', '$.obj.keys()~').raiseError()
    # list functions compose on a synthesized list: count/length agree, index/aggregate work
    r.expect('JSON.GET', 'd', '$.obj.keys().count()').equal('[2]')
    r.expect('JSON.GET', 'd', '$.obj.keys().length()').equal('[2]')
    r.expect('JSON.GET', 'd', '$.obj.keys().first()').equal('["x"]')
    r.expect('JSON.GET', 'd', '$.obj.keys().index(1)').equal('["y"]')
    # a multi-match receiver yields each matched object's keys, flattened (`~` too)
    r.expect('JSON.SET', 'm', '$', json.dumps({"a": [{"x": 1, "y": 2}, {"z": 3}]})).ok()
    r.expect('JSON.GET', 'm', '$.a[*].keys()').equal('["x","y","z"]')
    r.expect('JSON.GET', 'm', '$.a[*]~').equal('["x","y","z"]')
    # a Nothing append argument propagates -> the whole result is Nothing
    r.expect('JSON.SET', 'd3', '$', json.dumps({"arr": [1, 2, 3], "other": [4, 5]})).ok()
    r.expect('JSON.GET', 'd3', '$.arr.append($.missing)').equal('[]')
    # a multi-value append argument is wrapped as one element (not spread)
    r.expect('JSON.GET', 'd3', '$.arr.append($.other)').equal('[1,2,3,[4,5]]')
    # multiple append arguments are each appended in order; the document is unchanged
    r.expect('JSON.GET', 'd3', '$.arr.append(9,10)').equal('[1,2,3,9,10]')
    r.expect('JSON.GET', 'd3', '$.arr.append($.other,9)').equal('[1,2,3,[4,5],9]')
    r.expect('JSON.GET', 'd3', '$.arr.append($.other[*],9)').equal('[1,2,3,[4,5],9]')
    r.expect('JSON.GET', 'd3', '$.arr.append(9,$.missing)').equal('[]')
    r.expect('JSON.GET', 'd3', '$').equal('[{"arr":[1,2,3],"other":[4,5]}]')

def testMerge(env):
    # Test JSON.MERGE
    r = env

    # Test with root path $
    r.assertOk(r.execute_command('JSON.SET', 'test_merge', '$', '{"a":{"b":{"c":"d"}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge', '$', '{"a":{"b":{"e":"f"}}}'))
    r.expect('JSON.GET', 'test_merge').equal('{"a":{"b":{"c":"d","e":"f"}}}')

    # Test with root path path $.a.b
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge', '$.a.b', '{"h":"i"}'))
    r.expect('JSON.GET', 'test_merge').equal('{"a":{"b":{"c":"d","e":"f","h":"i"}}}')

    # Test with null value to delete a value
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge', '$.a.b', '{"c":null}'))
    r.expect('JSON.GET', 'test_merge').equal('{"a":{"b":{"h":"i","e":"f"}}}')

    # Test merge error - invalid JSON
    r.expect('JSON.MERGE', 'test_merge', '$.a', '{"b":{"h":"i" "bye"}}').error().contains("expected")

    # Test with none existing key with path $.a
    r.expect('JSON.MERGE', 'test_merge_new', '$.a', '{"a":"i"}').raiseError()

    # Test with none existing key -> create key
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_new', '$', '{"h":"i"}'))
    r.expect('JSON.GET', 'test_merge_new').equal('{"h":"i"}')


def testMergeArray(env):
    # Test JSON.MERGE with arrays
    r = env

    # Test merge on an array
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_array', '$', '{"a":{"b":{"c":["d","e"]}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_array', '$.a.b.c', '["f"]'))
    r.expect('JSON.GET', 'test_merge_array').equal('{"a":{"b":{"c":["f"]}}}')

    # Test merge an array on a value
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_array', '$', '{"a":{"b":{"c":"d"}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_array', '$.a.b.c', '["f"]'))
    r.expect('JSON.GET', 'test_merge_array').equal('{"a":{"b":{"c":["f"]}}}')

    # Test with null value to delete an array value
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_array', '$', '{"a":{"b":{"c":["d","e"]}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_array', '$.a.b', '{"c":null}'))
    r.expect('JSON.GET', 'test_merge_array').equal('{"a":{"b":{}}}')


def testMergeDynamicPath(env):
    # Test JSON.MERGE with dynamic jsonpath
    r = env

    # Test with simple dynamic path
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_dynamic', '$', '{"a1":{"b":{"c":1}},"a2":{"b":{"c":2}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_dynamic', '$..b', '{"f":3}'))
    r.expect('JSON.GET', 'test_merge_dynamic', '$..b').equal('[{\"c\":1,\"f\":3},{\"c\":2,\"f\":3}]')

    # Test with overlapping dynamic path
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_dynamic', '$', '{"a1":{"b":{"b":1}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_dynamic', '$..b', '{"f":3}'))
    r.expect('JSON.GET', 'test_merge_dynamic').equal('{"a1":{"b":{"b":{"f":3},"f":3}}}')

    # Test with overriding dynamic path
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_dynamic', '$', '{"a1":{"b":{"f":{"b":1}}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_dynamic', '$..b', '{"f":3}'))
    r.expect('JSON.GET', 'test_merge_dynamic').equal('{"a1":{"b":{"f":3}}}')


def testMergeNested(env):
    # Test JSON.MERGE with nested value
    r = env

    # Test with simple nested merge
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_nested', '$', '{"a":{"b":{"f":{"b":1}}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_nested', '$.a', '{"b":{"f":{"c":3}}}'))
    r.expect('JSON.GET', 'test_merge_nested').equal('{"a":{"b":{"f":{"b":1,"c":3}}}}')

    # Test with simple nested merge
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_nested', '$', '{"a":{"b":{"f1":{"b1":1},"f2":{"b2":2}}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_nested', '$.a', '{"b":{"f1":{"c1":3},"f2":{"c2":4}}}'))
    r.expect('JSON.GET', 'test_merge_nested').equal('{"a":{"b":{"f1":{"b1":1,"c1":3},"f2":{"b2":2,"c2":4}}}}')

    # Test with simple nested merge on dynamic path
    r.assertOk(r.execute_command('JSON.SET', 'test_merge_nested', '$', '{"a":{"b1":{"f":{"c1":1}}, "b2":{"f":{"c2":2}}}}'))
    r.assertOk(r.execute_command('JSON.MERGE', 'test_merge_nested', '$.a.*', '{"f":{"t":6}}'))
    r.expect('JSON.GET', 'test_merge_nested').equal('{"a":{"b1":{"f":{"c1":1,"t":6}},"b2":{"f":{"c2":2,"t":6}}}}')


def testUnicodeCharacters(env):
    # Test unicode strings parsing and processing.

    r = env

    r.assertOk(r.execute_command('JSON.SET', 'test', '$', '{"\u00a0": "⍢∪⇰"}'))
    r.expect('JSON.GET', 'test', '$').equal('[{"\u00a0":"⍢∪⇰"}]')

    r.assertOk(r.execute_command('JSON.SET', 'test', '$', '{"\u00a0": { "name": "\u00a0\u00a0" } }'))
    r.expect('JSON.GET', 'test', '$').equal('[{"\u00a0":{"name":"\u00a0\u00a0"}}]')

def test_promote_u64_to_f64(env):
    r = env
    i64max = 2 ** 63 - 1
    
    # i64 + i64 behaves normally
    r.expect('JSON.SET', 'num', '$', 0).ok()
    r.expect('JSON.TYPE', 'num', '$').equal(['integer'])
    res = r.execute_command('JSON.GET', 'num', '$')
    val = json.loads(res)[0]
    r.assertEqual(val, 0)
    res = r.execute_command('JSON.NUMINCRBY', 'num', '$', i64max)
    val = json.loads(res)[0]
    r.assertEqual(val, i64max)                            # i64 + i64 no overflow
    r.assertNotEqual(val, float(i64max))                  # i64max is not representable as f64
    r.expect('JSON.TYPE', 'num', '$').equal(['integer'])  # no promotion
    r.expect('JSON.NUMINCRBY', 'num', '$', 1).raiseError().contains('overflow')
    res = r.execute_command('JSON.GET', 'num', '$')
    val = json.loads(res)[0]
    r.assertEqual(val, i64max)                            # value unchanged after overflow
    r.expect('JSON.TYPE', 'num', '$').equal(['integer'])  # no promotion

    # i64 + u64 used to have inconsistent behavior
    r.expect('JSON.SET', 'num', '$', 0).ok()
    res = r.execute_command('JSON.NUMINCRBY', 'num', '$', i64max + 2)
    val = json.loads(res)[0]
    r.assertNotEqual(val, -(i64max + 1) + 1)             # i64 + u64 is not i64
    r.assertNotEqual(val, i64max + 2)                    # i64 + u64 is not u64
    r.assertEqual(val, float(i64max + 2))                # i64 + u64 promotes to f64. as prior, not breaking
    r.expect('JSON.TYPE', 'num', '$').equal(['number'])  # promoted

    # u64 + i64 used to crash
    r.expect('JSON.SET', 'num', '$', i64max + 1).ok()
    r.expect('JSON.TYPE', 'num', '$').equal(['integer']) # as prior, not breaking
    res = r.execute_command('JSON.GET', 'num', '$')
    val = json.loads(res)[0]
    r.assertNotEqual(val, -(i64max + 1))                 # not i64
    r.assertEqual(val, i64max + 1)                       # as prior, not breaking
    res = r.execute_command('JSON.NUMINCRBY', 'num', '$', 1)
    val = json.loads(res)[0]
    r.assertNotEqual(val, -(i64max + 1) + 1)             # u64 + i64 is not i64
    r.assertNotEqual(val, i64max + 2)                    # u64 + i64 is not u64
    r.assertEqual(val, float(i64max + 2))                # u64 + i64 promotes to f64. used to crash
    r.expect('JSON.TYPE', 'num', '$').equal(['number'])  # promoted

    # u64 + u64 used to have inconsistent behavior
    r.expect('JSON.SET', 'num', '$', i64max + 1).ok()
    r.expect('JSON.CLEAR', 'num', '$').equal(1)          # clear u64 used to crash
    r.expect('JSON.SET', 'num', '$', i64max + 1).ok()
    res = r.execute_command('JSON.NUMINCRBY', 'num', '$', i64max + 2)
    val = json.loads(res)[0]
    r.assertNotEqual(val, -(i64max + 1) + i64max + 2)    # u64 + u64 is not i64
    r.assertNotEqual(val, 2)                             # u64 + u64 is not u64
    r.assertEqual(val, float(2 * i64max + 3))            # u64 + u64 promotes to f64. as prior, not breaking
    r.expect('JSON.TYPE', 'num', '$').equal(['number'])  # promoted


def test_mset_replication_in_aof(env):
    env.skipOnCluster()
    env = Env(useAof=True)
    with env.getClusterConnectionIfNeeded() as r:
        r.execute_command('config', 'set', 'notify-keyspace-events', 'KEA')

        pubsub = r.pubsub()
        pubsub.psubscribe('__key*')

        time.sleep(1)
        env.assertEqual('psubscribe', pubsub.get_message(timeout=1)['type'])

        command = [b'JSON.MSET']
        data = 'a' * 100
        num_params = 5
        for i in range(0, num_params):
            key = f'k:{i}'
            value = json.dumps({"data": data})
            command.append(key.encode())
            command.append(b'$')
            command.append(value.encode())
        env.expect(*command).ok()

        for i in range(0, num_params):
            msg = pubsub.get_message(timeout=1)
            env.assertEqual(msg['data'], 'json.mset')
            env.assertEqual(msg['type'], 'pmessage')
            msg = pubsub.get_message(timeout=1)
            env.assertEqual(msg['data'], f'k:{i}')
            env.assertEqual(msg['type'], 'pmessage')

    # verify JSON.MSET is appearing in the AOF once only
    role = 'master'
    aof_fn = env.envRunner._getFileName(role, '.aof.1.incr.aof')
    with open(f'{env.logDir}/appendonlydir/{aof_fn}', 'r') as fd:
        aof_content = [l for l in fd.readlines() if 'JSON.MSET' in l]
        assert(len(aof_content) == 1)


def test_json_set_rejects_trailing_characters(env):
    """Literals with trailing characters must be rejected, not silently truncated."""
    r = env
    r.expect('JSON.SET', 'k', '$', 'trueabc').raiseError()
    r.expect('JSON.SET', 'k', '$', 'falseabc').raiseError()
    r.expect('JSON.SET', 'k', '$', 'nullabc').raiseError()
    r.expect('JSON.SET', 'k', '$', '[1,2,3]1').raiseError()
    r.expect('JSON.SET', 'k', '$', '{"a":1}x').raiseError()
    r.expect('JSON.SET', 'k', '$', '123abc').raiseError()

    # Valid values must still be accepted
    r.expect('JSON.SET', 'k', '$', 'true').ok()
    r.expect('JSON.SET', 'k', '$', 'false').ok()
    r.expect('JSON.SET', 'k', '$', 'null').ok()
    r.expect('JSON.SET', 'k', '$', '[1,2,3]').ok()
    r.expect('JSON.SET', 'k', '$', '{"a":1}').ok()
    r.expect('JSON.SET', 'k', '$', '123').ok()

def test_recursive_descent(env):
    r = env
    r.expect('JSON.SET', 'k', '$', '[{"a":1}]').ok()
    r.expect('JSON.SET', 'k', '$..*', '[{"a":1}]').ok()
    r.expect('JSON.GET', 'k', '$').equal('[[[{"a":1}]]]')

def test_json_del_matches_with_numeric_pathes(env):
    r = env
    r.expect(
        "JSON.SET",
        "k",
        "$",
        '[{"x":1},{"x":2},{"x":3},{"x":4},{"x":5},{"x":6},{"x":7},{"x":8},{"x":9},{"x":10},{"x":11},{"x":12}]',
    ).ok()
    r.expect("JSON.DEL", "k", "$[?(@.x>0)]").equal(12)

    r.expect(
        "JSON.SET",
        "k",
        "$",
        '[{"x":11},{"x":2},{"x":3},{"x":4},{"x":5},{"x":6},{"x":7},{"x":8},{"x":9},{"x":10},{"x":20},{"x":30},{"x":40},{"x":50},{"x":60},{"x":70},{"x":80},{"x":90},{"x":100}]',
    ).ok()
    r.expect("JSON.DEL", "k", "$[?(@.x>10)]").equal(10)

    r.expect(
        "JSON.SET",
        "k",
        "$",
        '[{"x":10},{"x":20},{"x":30},{"x":40},{"x":50},{"x":60},{"x":70},{"x":80},{"x":90},{"x":100},{"x":9},{"x":120}]',
    ).ok()
    r.expect("JSON.DEL", "k", "$[?(@.x>10)]").equal(10)

    r.expect(
        "JSON.SET",
        "k",
        "$",
        '[{"x":11}, {"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11},{"x":11}]',
    ).ok()
    r.expect("JSON.DEL", "k", "$[?(@.x>10)]").equal(21)

def test_json_del_matches_with_object_pathes(env):
    r = env
    r.expect("JSON.SET", "test", "$", '{"root" : {"1" : {"value":1},"2" : {"value":2},"3" : {"value":3},"4" : {"value":4},"5" : {"value":5}}}').ok()
    r.expect("JSON.DEL", "test", "$.root[?(@.value > 2)]").equal(3)
    r.expect("JSON.GET", "test", "$").equal('[{"root":{"1":{"value":1},"2":{"value":2}}}]')

def testArrtNumericArrayTypesOperations(env):
    """Test commands with numeric array types"""
    r = env

    numeric_types = {
        # type -> (array, index to check, value to insert)
        'I8'   : ([-128, 0, 127, -1], 2, -64),     
        'U8'   : ([180, 181, 160, 42], 2, 75),       
        'I16'  : ([-32768, 0, 32767, -12345], 2, 12345),
        'U16'  : ([32768, 65535, 65534], 2, 54321), 
        'I32'  : ([-214748364, 0, 214748364, -100000], 2, 100000),
        'U32'  : ([2147483648, 2147483650, 3147483648, 3247483648], 2, 3147483649),  
        'F32'  : ([0.0, 1.5, -113.75, 0.74], 2, 2.71828),       
        'I64'  : ([0, 3294967295, -4294967295], 2, 12345645), 
        'U64'  : ([9223372036854775808, 9323372036854775809, 9423372036854775909, 9523372036854775909], 2, 25666),
        'F64'  : ([0.0, 1.5, -1.7e308, 1.7e308], 2, 3.141592653589793),
    }
    for (numeric_type, (array, index, value)) in numeric_types.items():
        r.assertOk(r.execute_command('JSON.SET', f'test_{numeric_type}',
                                    '.', json.dumps(array)))
        r.assertEqual(r.execute_command('JSON.ARRINDEX', f'test_{numeric_type}', '.', array[index]), index)
        r.assertEqual(r.execute_command('JSON.ARRAPPEND', f'test_{numeric_type}', '.', value), len(array) + 1)
        r.assertEqual(r.execute_command('JSON.ARRINDEX', f'test_{numeric_type}', '.', value), len(array))
        r.assertEqual(r.execute_command('JSON.GET', f'test_{numeric_type}', f'.[{len(array)}]'), str(value))
        r.assertEqual(r.execute_command('JSON.NUMINCRBY', f'test_{numeric_type}', f'.[{len(array)}]', 1), str(value + 1))
        r.assertEqual(r.execute_command('JSON.GET', f'test_{numeric_type}', f'.[{len(array)}]'), str(value + 1))
        r.assertEqual(r.execute_command('JSON.NUMINCRBY', f'test_{numeric_type}', f'.[{len(array)}]', 1.0), str(float(value + 2)))
        r.assertEqual(r.execute_command('JSON.GET', f'test_{numeric_type}', f'.[{len(array)}]'), str(float(value + 2)))
        r.assertOk(r.execute_command('JSON.SET', f'test_{numeric_type}', '.[0]', value))
        r.assertEqual(r.execute_command('JSON.GET', f'test_{numeric_type}', f'.[0]'), str(value))
        r.assertEqual(r.execute_command('JSON.ARRINSERT', f'test_{numeric_type}', '.', 0, value), len(array) + 2)
        r.assertEqual(r.execute_command('JSON.GET', f'test_{numeric_type}', f'.[0]'), str(value))
        r.assertEqual(r.execute_command('JSON.ARRTRIM', f'test_{numeric_type}', '.', 0, len(array) + 2), len(array) + 2)

def testArrNumericArrayNumericOperstionsWithDoubleValues(env):
    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '[1,2,3,4,5]'))
    r.assertEqual(r.execute_command('JSON.NUMINCRBY', 'test', '.[0]', 1.5), str(2.5))
    r.assertEqual(r.execute_command('JSON.GET', 'test', '.[0]'), str(2.5))
    r.assertEqual(r.execute_command('JSON.NUMMULTBY', 'test', '.[1]', 3.2), str(6.4))
    r.assertEqual(r.execute_command('JSON.GET', 'test', '.[1]'), str(6.4))

def testJsonDocLimitsInSet(env):
    """
    Test that we cannot set a JSON document depth more than 128, nor query deeper than 128.
    """
    r = env
    key = 'test'
    depth = 128
    doc = nest_object(depth, 5, "__leaf", 42)
    r.expect('JSON.SET', key, '$', doc).ok()

    # Cannot set a JSON document depth more than 128
    new_leaf = json.dumps({'a': {}})
    r.assertEqual(r.execute_command("JSON.SET", key, '$..__leaf', new_leaf), None)

    # test get value
    r.assertEqual(r.execute_command("JSON.GET", key, '$..__leaf'), '[42]')

    depth = 57
    doc = nest_object(depth, 5, "__leaf", 42)
    r.expect('JSON.SET', key, '$', doc).ok()

    depth = 100
    doc_2 = nest_object(depth, 5, "__leaf", 128)
    # Another check for recursion limit exceeded
    r.assertEqual(r.execute_command("JSON.SET", key, '$..__leaf', doc_2), None)

    # Test wit hvalue in middle of the document
    value = json.dumps(
        {
            "a":{"b": "c"}
        }
    )
    r.expect('JSON.SET', key, '$', value).ok()
    
    depth = 128
    doc = nest_object(depth, 5, "__leaf", 42)
    r.assertEqual(r.execute_command('JSON.SET', key, '$.a', doc), None)

def testJsonDicLimitsInMSet(env):
    r = env
    depth = 200
    doc = nest_object(depth, 5, "__leaf", 42)
    doc_2 = nest_object(5, 5, "__leaf", 128)
    
    r.expect('JSON.MSET', 'test_1{s}', '$', doc, 'test_2{s}', '$', doc_2).raiseError().contains("recursion limit exceeded")

    depth = 57
    doc = nest_object(depth, 5, "__leaf", 42)
    r.expect('JSON.SET', 'test_1{s}', '$', doc).ok()

    depth = 100
    doc_2 = nest_object(depth, 5, "__leaf", 128)

    # test_1 doc is not updated due to depth limit exceeded, so MSET must
    # report overall failure even though test_2 did get updated.
    r.assertEqual(r.execute_command('JSON.MSET', 'test_1{s}', '$..__leaf', doc_2, 'test_2{s}', '$', doc_2), None)

    r.assertEqual(r.execute_command("JSON.GET", 'test_1{s}', '$..__leaf'), '[42]')

def testJsonDicLimitsInArrInsert(env):
    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"a": [1,2,3,4,5]}'))
    depth = 128
    big_doc = nest_object(depth, 5, "__leaf", 42)
    index = 5
    r.expect('JSON.ARRINSERT', 'test', '.a', index, 6, 7, 8, big_doc).raiseError().contains("recursion limit exceeded")

def testJsonDicLimitsInArrAppend(env):
    r = env
    r.assertOk(r.execute_command('JSON.SET', 'test', '.', '{"a": [1,2,3,4,5]}'))
    depth = 128
    big_doc = nest_object(depth, 5, "__leaf", 42)
    r.expect('JSON.ARRAPPEND', 'test', '.a', 6, 7, 8, big_doc).raiseError().contains("recursion limit exceeded")

def testJsonDicLimitsInMerge(env):
    # test merge value at path $..__leaf
    r = env
    key = 'merge_depth_test'
    base_doc = {
        "branch": json.loads(nest_object(80, 3, "__leaf", "val2")),   # __leaf at depth 80 (will exceed with patch depth 60)
    }
    r.assertOk(r.execute_command('JSON.SET', key, '$', json.dumps(base_doc)))

    merge_patch = json.loads(nest_object(60, 3, "__soemthing", "merged_value"))

    # Merge should FAIL on because branch.__leaf + patch would exceed depth 128
    r.expect('JSON.MERGE', key, '$..__leaf', json.dumps(merge_patch)).equal(None)

# class CacheTestCase(BaseReJSONTest):
#     @property
#     def module_args(env):
#         return ['CACHE', 'ON']
#
#     def testLruCache(self):
#         def cacheItems():
#             return getCacheInfo(r)['items']
#         def cacheBytes():
#             return getCacheInfo(r)['bytes']
#
#         r.cmd('JSON.SET', 'myDoc', '.', json.dumps({
#             'foo': 'fooValue',
#             'bar': 'barValue',
#             'baz': 'bazValue',
#             'key\\': 'escapedKey'
#         }))
#
#         res = r.cmd('JSON.GET', 'myDoc', 'foo')
#         r.assertEqual(1, cacheItems())
#         r.assertEqual('"fooValue"', res)
#         r.assertEqual('"fooValue"', r.cmd('JSON.GET', 'myDoc', 'foo'))
#         r.assertEqual('"fooValue"', r.cmd('JSON.GET', 'myDoc', '.foo'))
#         # Get it again - item count should be the same
#         r.cmd('JSON.GET', 'myDoc', 'foo')
#         r.assertEqual(1, cacheItems())
#
#         res = r.cmd('JSON.GET', 'myDoc', '.')
#         # print repr(json.loads(res))
#         r.assertEqual({u'bar': u'barValue', u'foo': u'fooValue', u'baz': u'bazValue', u'key\\': u'escapedKey'},
#                          json.loads(res))
#
#         # Try to issue multiple gets
#         r.cmd('JSON.GET', 'myDoc', '.foo')
#         r.cmd('JSON.GET', 'myDoc', 'foo')
#         r.cmd('JSON.GET', 'myDoc', '.bar')
#         r.cmd('JSON.GET', 'myDoc', 'bar')
#
#         res = r.cmd('JSON.GET', 'myDoc', '.foo', 'foo', '.bar', 'bar', '["key\\"]')
#         # print repr(json.loads(res))
#         r.assertEqual({u'.foo': u'fooValue', u'foo': u'fooValue', u'bar': u'barValue', u'.bar': u'barValue', u'["key\\"]': u'escapedKey'}, json.loads(res))
#
#         r.cmd('JSON.DEL', 'myDoc', '.')
#         r.assertEqual(0, cacheItems())
#         r.assertEqual(0, cacheBytes())
#
#         # Try with an array document
#         r.cmd('JSON.SET', 'arr', '.', '[{}, 1,2,3,4]')
#         r.assertEqual('{}', r.cmd('JSON.GET', 'arr', '[0]'))
#         r.assertEqual(1, cacheItems())
#         r.assertEqual('{}', r.cmd('JSON.GET', 'arr', '[0]'))
#         r.assertEqual(1, cacheItems())
#         r.assertEqual('{}', r.cmd('JSON.GET', 'arr', '[0]'))
#
#         r.assertEqual('[{},1,2,3,4]', r.cmd('JSON.GET', 'arr', '.'))
#         r.assertEqual(2, cacheItems())
#
#         r.cmd('JSON.SET', 'arr', '[0].key', 'null')
#         r.assertEqual(0, cacheItems())
#
#         r.assertEqual('null', r.cmd('JSON.GET', 'arr', '[0].key'))
#         # NULL is still not cached!
#         r.assertEqual(0, cacheItems())
#
#         # Try with a document that contains top level object with an array child
#         r.cmd('JSON.DEL', 'arr', '.')
#         r.cmd('JSON.SET', 'mixed', '.', '{"arr":[{},\"Hello\",2,3,null]}')
#         r.assertEqual("\"Hello\"", r.cmd('JSON.GET', 'mixed', '.arr[1]'))
#         r.assertEqual(1, cacheItems())
#
#         r.cmd('JSON.ARRAPPEND', 'mixed', 'arr', '42')
#         r.assertEqual(0, cacheItems())
#         r.assertEqual("\"Hello\"", r.cmd('JSON.GET', 'mixed', 'arr[1]'))
#
#         # Test cache eviction
#         r.cmd('json._cacheinit', 4096, 20, 0)
#         keys = ['json_{}'.format(x) for x in range(10)]
#         paths = ['path_{}'.format(x) for x in xrange(100)]
#         doc = json.dumps({ p: "some string" for p in paths})
#
#         # 100k different path/key combinations
#         for k in keys:
#             r.cmd('JSON.SET', k, '.', doc)
#
#         # Now get 'em back all
#         for k in keys:
#             for p in paths:
#                 r.cmd('JSON.GET', k, p)
#         r.assertEqual(20, cacheItems())
#
#         r.cmd('json._cacheinit')

# class NoCacheTestCase(BaseReJSONTest):
#     def testNoCache(self):
#         def cacheItems():
#             return getCacheInfo(r)['items']
#         def cacheBytes():
#             return getCacheInfo(r)['bytes']
#
#         r.cmd('JSON.SET', 'myDoc', '.', json.dumps({
#             'foo': 'fooValue',
#             'bar': 'barValue',
#             'baz': 'bazValue',
#             'key\\': 'escapedKey'
#         }))
#
#         res = r.cmd('JSON.GET', 'myDoc', 'foo')
#         r.assertEqual(0, cacheItems())


def testArrInsertMultipleOperandDepths(env):
    for path in ('$.*', '.*'):
        env.expect('JSON.SET', 'doc', '$', '{"a":[],"b":[]}').ok()
        # Maximum depth must include every operand, not just the first one.
        too_deep = '[' * 126 + '0' + ']' * 126
        env.expect('JSON.ARRINSERT', 'doc', path, 0, '1', too_deep).raiseError().contains('recursion limit exceeded')
        env.expect('JSON.GET', 'doc').equal('{"a":[],"b":[]}')
        env.expect('JSON.ARRINSERT', 'doc', path, 0, '1', '{"nested":[2]}').equal([2, 2] if path.startswith('$') else 2)
        env.expect('JSON.GET', 'doc').equal('{"a":[1,{"nested":[2]}],"b":[1,{"nested":[2]}]}')
