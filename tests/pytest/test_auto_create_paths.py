# -*- coding: utf-8 -*-
"""
Auto-creation of deep paths.

Rather than keep two parallel files, every case below states its
expectation for *both* modes in one place, and two thin runners replay the whole
table against an enabled and a disabled env. The disabled column doubles as the
regression guard for today's behavior.

RLTest reuses one server per set of env params, so the two modes cannot be live
at the same time -- hence one env per test function rather than a pair inside
each test.
"""

import json
import tempfile
import time
from collections import namedtuple

from RLTest import Env, Defaults

Defaults.decode_responses = True

AUTO_CREATE_ARGS = 'json-auto-create-deep-paths yes'

#: The hash tag keeps both keys in one slot, so a multi-key JSON.MSET is not a
#: CROSSSLOT error under the oss-cluster topology.
KEY = 'k{s}'
KEY2 = 'k2{s}'

#: Expected outcomes. `OK`/`NIL` are literal replies; `ERR(fragment)` requires an
#: error whose message contains `fragment`.
OK = 'OK'
NIL = None

Err = namedtuple('Err', 'fragment')


def ERR(fragment):
    return Err(fragment)


#: doc      -- JSON to seed KEY with, or None to leave the key absent
#: cmd      -- the command to run, keys included, exactly as it goes on the wire
#: on/off   -- expected reply with the config enabled / disabled
#: doc_on   -- expected `JSON.GET KEY $` afterwards with the config enabled
#: doc_off  -- ditto, disabled. None means "don't check".
#: doc2*    -- the same four for KEY2, for the multi-key JSON.MSET cases. A case
#:             that wants KEY2 has to name it in `cmd` itself.
Case = namedtuple('Case', 'doc cmd on off doc_on doc_off doc2 doc2_on doc2_off')


def case(doc, cmd, on, off, doc_on=None, doc_off=None,
         doc2=None, doc2_on=None, doc2_off=None):
    return Case(doc, cmd, on, off, doc_on, doc_off, doc2, doc2_on, doc2_off)


def _env(enabled, **kwargs):
    # noDefaultModuleArgs: don't merge the global --module-args on top of ours.
    if enabled:
        return Env(moduleArgs=AUTO_CREATE_ARGS, noDefaultModuleArgs=True, **kwargs)
    return Env(noDefaultModuleArgs=True, **kwargs)


def _check(env, c, expected, expected_doc, expected_doc2, mode):
    """Run one case against one env and assert that mode's expectation."""
    env.cmd('DEL', KEY, KEY2)
    for key, doc in ((KEY, c.doc), (KEY2, c.doc2)):
        if doc is not None:
            env.expect('JSON.SET', key, '$', doc).ok()

    label = '[%s] %s %r on %r' % (mode, c.cmd[0], c.cmd[1:], c.doc)
    attempt = env.expect(*c.cmd)
    if isinstance(expected, Err):
        attempt.raiseError().contains(expected.fragment)
    elif expected is NIL:
        attempt.equal(None)
    else:
        attempt.equal(expected)

    for key, doc in ((KEY, expected_doc), (KEY2, expected_doc2)):
        if doc is not None:
            env.assertEqual(env.cmd('JSON.GET', key, '$'), doc, message=label)


DEEP = '$.' + '.'.join('a%d' % i for i in range(200))

CASES = [
    # ---------------- JSON.SET, existing key ----------------
    # a whole missing chain
    case('{"a":{}}', ('JSON.SET', KEY, '$.a.b.c', '5'),
         OK, NIL, '[{"a":{"b":{"c":5}}}]', '[{"a":{}}]'),
    case('{}', ('JSON.SET', KEY, '$.a.b.c.d', '5'),
         OK, NIL, '[{"a":{"b":{"c":{"d":5}}}}]', '[{}]'),
    # only the final key missing: has always worked
    case('{"a":{}}', ('JSON.SET', KEY, '$.a.b', '5'),
         OK, OK, '[{"a":{"b":5}}]', '[{"a":{"b":5}}]'),
    # siblings survive
    case('{"a":{"keep":1}}', ('JSON.SET', KEY, '$.a.b.c', '5'),
         OK, NIL, '[{"a":{"keep":1,"b":{"c":5}}}]', '[{"a":{"keep":1}}]'),
    # a non-object in the way is a nil, never an error
    case('{"a":3}', ('JSON.SET', KEY, '$.a.b.c', '5'),
         NIL, NIL, '[{"a":3}]', '[{"a":3}]'),
    case('{"a":[1,2]}', ('JSON.SET', KEY, '$.a.b', '5'),
         NIL, NIL, '[{"a":[1,2]}]', '[{"a":[1,2]}]'),
    # descent through an existing array element is fine
    case('{"a":[{},{}]}', ('JSON.SET', KEY, '$.a[1].b.c', '5'),
         OK, NIL, '[{"a":[{},{"b":{"c":5}}]}]', '[{"a":[{},{}]}]'),

    # ---------------- JSON.SET, absent key ----------------
    case(None, ('JSON.SET', KEY, '$.a.b.c', '5'),
         OK, ERR('new objects must be created at the root'),
         '[{"a":{"b":{"c":5}}}]'),
    case(None, ('JSON.SET', KEY, '$.a', '5'),
         OK, ERR('new objects must be created at the root'), '[{"a":5}]'),
    case(None, ('JSON.SET', KEY, '$.a.b', '{"d":{}}'),
         OK, ERR('new objects must be created at the root'),
         '[{"a":{"b":{"d":{}}}}]'),
    # a segment we cannot invent keeps the error in both modes
    case(None, ('JSON.SET', KEY, '$.a[0].b', '5'),
         ERR('new objects must be created at the root'),
         ERR('new objects must be created at the root')),
    case(None, ('JSON.SET', KEY, '$..a', '5'),
         ERR('new objects must be created at the root'),
         ERR('new objects must be created at the root')),

    # ---------------- NX / XX ----------------
    # XX means "only update what exists", so it must never create
    case('{}', ('JSON.SET', KEY, '$.a.b.c', '5', 'XX'), NIL, NIL, '[{}]', '[{}]'),
    case(None, ('JSON.SET', KEY, '$.a.b', '5', 'XX'), NIL, NIL),
    # NX creates
    case('{}', ('JSON.SET', KEY, '$.a.b.c', '5', 'NX'),
         OK, NIL, '[{"a":{"b":{"c":5}}}]', '[{}]'),
    # ... but never overwrites
    case('{"a":{"b":{"c":1}}}', ('JSON.SET', KEY, '$.a.b.c', '5', 'NX'),
         NIL, NIL, '[{"a":{"b":{"c":1}}}]', '[{"a":{"b":{"c":1}}}]'),

    # ---------------- multi-target paths ----------------
    # a union creates the missing target and updates the existing one
    case('{"a":{},"b":{"c":1}}', ('JSON.SET', KEY, "$['a','b'].c", '9'),
         OK, OK, '[{"a":{"c":9},"b":{"c":9}}]', '[{"a":{},"b":{"c":9}}]'),
    # non-object matches are skipped rather than failing the command
    case('{"p":{},"q":{},"s":"str"}', ('JSON.SET', KEY, '$.*.n', '7'),
         OK, ERR('static path'),
         '[{"p":{"n":7},"q":{"n":7},"s":"str"}]', '[{"p":{},"q":{},"s":"str"}]'),
    # a descendant matches the root as well as every node below it
    case('{"a":{}}', ('JSON.SET', KEY, '$..n', '7'),
         OK, ERR('static path'), '[{"a":{"n":7},"n":7}]', '[{"a":{}}]'),
    case('{"a":[{},{},{}]}', ('JSON.SET', KEY, '$.a[0:2].b', '7'),
         OK, ERR('static path'),
         '[{"a":[{"b":7},{"b":7},{}]}]', '[{"a":[{},{},{}]}]'),

    # ------ a path that matches but creates nothing still updates ------
    # creation must not turn a working multi-target update into an error
    case('{"a":{"a":1}}', ('JSON.SET', KEY, '$..a', '5'),
         OK, OK, '[{"a":5}]', '[{"a":5}]'),
    case('{"p":{"n":1},"q":{"n":2}}', ('JSON.SET', KEY, '$.*.n', '9'),
         OK, OK, '[{"p":{"n":9},"q":{"n":9}}]', '[{"p":{"n":9},"q":{"n":9}}]'),
    case('{"arr":[1,2]}', ('JSON.SET', KEY, '$..[0]', '9'),
         OK, OK, '[{"arr":[9,2]}]', '[{"arr":[9,2]}]'),
    case('{"a":{"a":1}}', ('JSON.MERGE', KEY, '$..a', '{"a":"b"}'),
         OK, OK, '[{"a":{"a":{"a":"b"}}}]', '[{"a":{"a":{"a":"b"}}}]'),

    # ---------------- array indexes are never created ----------------
    case('{"arr":[]}', ('JSON.SET', KEY, '$.arr[0]', '7'),
         ERR('array index out of range'), ERR('array index out of range'),
         '[{"arr":[]}]', '[{"arr":[]}]'),
    case('{"arr":[]}', ('JSON.SET', KEY, '$.a.b[0]', '7'),
         ERR('array index out of range'), ERR('array index out of range')),
    case('{"arr":[]}', ('JSON.SET', KEY, '$..[9]', '7'),
         ERR('static path'), ERR('static path')),

    # ---------------- JSON.MERGE ----------------
    case('{"a":{}}', ('JSON.MERGE', KEY, '$.a.b.c', '5'),
         OK, NIL, '[{"a":{"b":{"c":5}}}]', '[{"a":{}}]'),
    case(None, ('JSON.MERGE', KEY, '$.a.b.c', '5'),
         OK, ERR('new objects must be created at the root'),
         '[{"a":{"b":{"c":5}}}]'),
    case('{"a":{}}', ('JSON.MERGE', KEY, '$.a.b', '5'),
         OK, OK, '[{"a":{"b":5}}]', '[{"a":{"b":5}}]'),
    case(None, ('JSON.MERGE', KEY, '$.a[0].b', '5'),
         ERR('new objects must be created at the root'),
         ERR('new objects must be created at the root')),
    case('{"a":{},"b":{"c":{"x":1}}}', ('JSON.MERGE', KEY, "$['a','b'].c", '{"y":2}'),
         OK, OK,
         '[{"a":{"c":{"y":2}},"b":{"c":{"x":1,"y":2}}}]',
         '[{"a":{},"b":{"c":{"x":1,"y":2}}}]'),
    case('{"items":[{},{"details":{"keep":1}},3]}',
         ('JSON.MERGE', KEY, '$.items[*].details.profile', '{"active":true}'),
         OK, ERR('wrong static path'),
         '[{"items":[{"details":{"profile":{"active":true}}},'
         '{"details":{"keep":1,"profile":{"active":true}}},3]}]',
         '[{"items":[{},{"details":{"keep":1}},3]}]'),
    # A top-level null patch replaces; it only deletes as an object member. So a
    # created path holding null matches merging null into one that already
    # exists -- neither deletes anything.
    case('{"a":{"b":1}}', ('JSON.MERGE', KEY, '$.a', 'null'),
         OK, OK, '[{"a":null}]', '[{"a":null}]'),
    case('{}', ('JSON.MERGE', KEY, '$.a.b', 'null'),
         OK, NIL, '[{"a":{"b":null}}]', '[{}]'),
    case('{"a":{"b":1,"c":2}}', ('JSON.MERGE', KEY, '$.a', '{"b":null}'),
         OK, OK, '[{"a":{"c":2}}]', '[{"a":{"c":2}}]'),

    # ---------------- JSON.MSET ----------------
    case('{"a":{}}', ('JSON.MSET', KEY, '$.a.b.c', '5'),
         OK, NIL, '[{"a":{"b":{"c":5}}}]', '[{"a":{}}]'),
    case('{"a":{}}', ('JSON.MSET', KEY, '$.a.b', '5'),
         OK, OK, '[{"a":{"b":5}}]', '[{"a":{"b":5}}]'),
    case(None, ('JSON.MSET', KEY, '$.a.b.c', '5'),
         OK, ERR('new objects must be created at the root'),
         '[{"a":{"b":{"c":5}}}]'),
    case('{"a":{},"b":{"c":1}}', ('JSON.MSET', KEY, "$['a','b'].c", '9'),
         OK, OK, '[{"a":{"c":9},"b":{"c":9}}]', '[{"a":{},"b":{"c":9}}]'),
    case('{"a":{}}', ('JSON.MSET', KEY, '$..n', '7'),
         OK, ERR('static path'), '[{"a":{"n":7},"n":7}]', '[{"a":{}}]'),
    # A later triplet must see what an earlier one wrote, not the document the
    # command started with -- so the plan is made in the second pass.
    case(None, ('JSON.MSET', KEY, '$.a.b.c', '5', KEY, '$.d.e.f', '6'),
         OK, ERR('new objects must be created at the root'),
         '[{"a":{"b":{"c":5}},"d":{"e":{"f":6}}}]'),
    case('{}', ('JSON.MSET', KEY, '$.a.b', '1', KEY, '$.a.c', '2'),
         OK, NIL, '[{"a":{"b":1,"c":2}}]', '[{}]'),
    case('{}', ('JSON.MSET', KEY, '$.a.b', '1', KEY, '$.a.b', '2'),
         OK, NIL, '[{"a":{"b":2}}]', '[{}]'),
    # Replacing an ancestor with a scalar invalidates a later target. MSET
    # returns nil, keeps the earlier write, and still applies subsequent triplets.
    case('{"a":{"b":1}}',
         ('JSON.MSET', KEY, '$.a', '5', KEY, '$.a.b', '2', KEY, '$.after', '3'),
         NIL, NIL, '[{"a":5,"after":3}]', '[{"a":5,"after":3}]'),
    # Two keys at once, each creating its own chain.
    case('{}', ('JSON.MSET', KEY, '$.a.b', '1', KEY2, '$.c.d', '2'),
         OK, NIL, '[{"a":{"b":1}}]', '[{}]',
         doc2='{}', doc2_on='[{"c":{"d":2}}]', doc2_off='[{}]'),
    # ... and the second key does not have to exist either
    case('{"keep":1}', ('JSON.MSET', KEY, '$.x', '1', KEY2, '$.a.b', '2'),
         OK, ERR('new objects must be created at the root'),
         '[{"keep":1,"x":1}]', '[{"keep":1}]',
         doc2_on='[{"a":{"b":2}}]'),
    case('{"keep":1}', ('JSON.MSET', KEY, '$', '99', KEY2, '$.a[0].b', '5'),
         ERR('new objects must be created at the root'),
         ERR('new objects must be created at the root'),
         '[{"keep":1}]', '[{"keep":1}]'),

    # ---------------- JSON.ARRAPPEND ----------------
    # the created leaf is seeded with `[]`, then the append runs unchanged
    case('{"a":{}}', ('JSON.ARRAPPEND', KEY, '$.a.b', '1'),
         [1], [], '[{"a":{"b":[1]}}]', '[{"a":{}}]'),
    case('{}', ('JSON.ARRAPPEND', KEY, '$.a.b.c', '1', '2'),
         [2], [], '[{"a":{"b":{"c":[1,2]}}}]', '[{}]'),
    # legacy paths reply with the new length, and error on no match
    case('{"a":{}}', ('JSON.ARRAPPEND', KEY, '.a.b', '1'),
         1, ERR('Path does not exist or not an array'),
         '[{"a":{"b":[1]}}]', '[{"a":{}}]'),
    # an existing array is appended to, never reseeded
    case('{"a":{"b":[1]}}', ('JSON.ARRAPPEND', KEY, '$.a.b', '2'),
         [2], [2], '[{"a":{"b":[1,2]}}]', '[{"a":{"b":[1,2]}}]'),
    # a match of the wrong type keeps its own per-match null -- the seed only
    # ever lands where the path resolved to nothing
    case('{"a":"str"}', ('JSON.ARRAPPEND', KEY, '$.a', '1'),
         [None], [None], '[{"a":"str"}]', '[{"a":"str"}]'),
    # an absent key stays an error: only SET/MSET/MERGE create a document
    case(None, ('JSON.ARRAPPEND', KEY, '$.a.b', '1'),
         ERR("key that doesn't exist"), ERR("key that doesn't exist")),
    case('{"p":{},"q":{}}', ('JSON.ARRAPPEND', KEY, '$.*.n', '9'),
         [1, 1], [], '[{"p":{"n":[9]},"q":{"n":[9]}}]', '[{"p":{},"q":{}}]'),

    # ---------------- JSON.ARRINSERT ----------------
    case('{}', ('JSON.ARRINSERT', KEY, '$.a.b', '0', '1'),
         [1], [], '[{"a":{"b":[1]}}]', '[{}]'),
    # 0 is the only index an empty array can satisfy, so any other one creates
    # nothing at all rather than failing with a stray `[]` left behind
    case('{}', ('JSON.ARRINSERT', KEY, '$.a.b', '1', '1'),
         [], [], '[{}]', '[{}]'),
    # an existing array keeps every index it already supports
    case('{"a":{"b":[1,2]}}', ('JSON.ARRINSERT', KEY, '$.a.b', '1', '9'),
         [3], [3], '[{"a":{"b":[1,9,2]}}]', '[{"a":{"b":[1,9,2]}}]'),
    case('{"a":{}}', ('JSON.ARRINSERT', KEY, '.a.b', '0', '1'),
         1, ERR('Path does not exist or not an array'),
         '[{"a":{"b":[1]}}]', '[{"a":{}}]'),
    case(None, ('JSON.ARRINSERT', KEY, '$.a.b', '0', '1'),
         ERR("key that doesn't exist"), ERR("key that doesn't exist")),
    # a projection stays read-only for these too
    case('{"a":1}', ('JSON.ARRAPPEND', KEY, '$.a + 1', '1'),
         ERR('computed/projection expressions'),
         ERR('computed/projection expressions')),

    # ---------------- JSON.NUMINCRBY ----------------
    # `0` is the seed, so a created leaf answers with the increment itself.
    # Note RESP2 replies to a JSONPath here with a JSON *string*, not an array.
    case('{"a":{}}', ('JSON.NUMINCRBY', KEY, '$.a.b', '5'),
         '[5]', '[]', '[{"a":{"b":5}}]', '[{"a":{}}]'),
    case('{}', ('JSON.NUMINCRBY', KEY, '$.a.b.c', '2.5'),
         '[2.5]', '[]', '[{"a":{"b":{"c":2.5}}}]', '[{}]'),
    # legacy NUMINCRBY replies with the number as a string
    case('{"a":{}}', ('JSON.NUMINCRBY', KEY, '.a.b', '5'),
         '5', ERR('does not contains a number'),
         '[{"a":{"b":5}}]', '[{"a":{}}]'),
    case('{"a":"str"}', ('JSON.NUMINCRBY', KEY, '$.a', '5'),
         '[null]', '[null]', '[{"a":"str"}]', '[{"a":"str"}]'),
    case(None, ('JSON.NUMINCRBY', KEY, '$.a.b', '5'),
         ERR("key that doesn't exist"), ERR("key that doesn't exist")),
    # MULTBY and POWBY are excluded: `0 * n` and `0 ^ n` would fabricate an
    # answer, so they have no seed and create nothing in either mode.
    case('{}', ('JSON.NUMMULTBY', KEY, '$.a.b', '5'),
         '[]', '[]', '[{}]', '[{}]'),
    case('{}', ('JSON.NUMPOWBY', KEY, '$.a.b', '5'),
         '[]', '[]', '[{}]', '[{}]'),

    # ---------------- JSON.STRAPPEND ----------------
    case('{"a":{}}', ('JSON.STRAPPEND', KEY, '$.a.b', '"hi"'),
         [2], [], '[{"a":{"b":"hi"}}]', '[{"a":{}}]'),
    # an existing string is appended to, not reseeded
    case('{"s":"x"}', ('JSON.STRAPPEND', KEY, '$.s', '"y"'),
         [2], [2], '[{"s":"xy"}]', '[{"s":"xy"}]'),
    case('{"a":{}}', ('JSON.STRAPPEND', KEY, '.a.b', '"hi"'),
         2, ERR('not a string'), '[{"a":{"b":"hi"}}]', '[{"a":{}}]'),
    case(None, ('JSON.STRAPPEND', KEY, '$.a.b', '"hi"'),
         ERR("key that doesn't exist"), ERR("key that doesn't exist")),

    # ------ an operand the operation would reject creates nothing ------
    # The seed is written before the operation runs, so an operand that fails
    # further down would leave it behind on a command that errors out -- and an
    # errored command never reaches `apply_changes`, so that write would never
    # replicate. Both are refused before the seed instead.
    case('{}', ('JSON.NUMINCRBY', KEY, '$.a.b', 'notanumber'),
         ERR('expected ident'), '[]', '[{}]', '[{}]'),
    case('{}', ('JSON.NUMINCRBY', KEY, '$.a.b', '"5"'),
         ERR('bad input number'), '[]', '[{}]', '[{}]'),
    case('{}', ('JSON.STRAPPEND', KEY, '$.a.b', '5'),
         ERR('expected string'), [], '[{}]', '[{}]'),
    case('{}', ('JSON.STRAPPEND', KEY, '$.a.b', 'notjson'),
         ERR('expected ident'), [], '[{}]', '[{}]'),
    # A path that resolves seeds nothing, so a bad operand there keeps the
    # per-match reply it has always had rather than becoming an error.
    case('{"a":"str"}', ('JSON.NUMINCRBY', KEY, '$.a', '"5"'),
         '[null]', '[null]', '[{"a":"str"}]', '[{"a":"str"}]'),

    # ------ bracket notation: a created key keeps its exact name ------
    case('{}', ('JSON.SET', KEY, '$["a.b"].c', '5'),
         OK, NIL, '[{"a.b":{"c":5}}]', '[{}]'),
    case('{}', ('JSON.SET', KEY, "$['x y']['z']", '5'),
         OK, NIL, '[{"x y":{"z":5}}]', '[{}]'),
    case('{}', ('JSON.SET', KEY, '$["q\\"t"].v', '5'),
         OK, NIL, '[{"q\\"t":{"v":5}}]', '[{}]'),
    case('{}', ('JSON.SET', KEY, '$["שלום"].v', '5'),
         OK, NIL, '[{"שלום":{"v":5}}]', '[{}]'),
    case('{}', ('JSON.SET', KEY, '$[""].v', '5'),
         OK, NIL, '[{"":{"v":5}}]', '[{}]'),
    # a quoted number is an object key, never an array index
    case('{}', ('JSON.SET', KEY, '$["0"].v', '5'),
         OK, NIL, '[{"0":{"v":5}}]', '[{}]'),
    # an existing dotted key is descended into, not split
    case('{"a.b":{}}', ('JSON.SET', KEY, '$["a.b"].c.d', '5'),
         OK, NIL, '[{"a.b":{"c":{"d":5}}}]', '[{"a.b":{}}]'),
    case('{"a.b":{}}', ('JSON.ARRAPPEND', KEY, '$["a.b"]["x y"]', '1'),
         [1], [], '[{"a.b":{"x y":[1]}}]', '[{"a.b":{}}]'),
    case(None, ('JSON.SET', KEY, '$["a.b"]["c d"]', '5'),
         OK, ERR('new objects must be created at the root'), '[{"a.b":{"c d":5}}]'),

    # ---------------- legacy and projection paths ----------------
    # legacy (dot) paths create too
    case('{"a":{}}', ('JSON.SET', KEY, '.a.b.c', '5'),
         OK, NIL, '[{"a":{"b":{"c":5}}}]', '[{"a":{}}]'),
    # a computed expression is read-only in both modes
    case('{"a":1}', ('JSON.SET', KEY, '$.a + 1', '5'),
         ERR('computed/projection expressions'),
         ERR('computed/projection expressions')),
    case('{"a":1}', ('JSON.SET', KEY, '$.a + 1', '5', 'NX'),
         ERR('computed/projection expressions'),
         ERR('computed/projection expressions'), '[{"a":1}]', '[{"a":1}]'),

    # ------ value formats survive creation (the leaf is never re-serialized) --
    case('{}', ('JSON.SET', KEY, '$.a.b', '{"x":[1,2],"y":null}'),
         OK, NIL, '[{"a":{"b":{"x":[1,2],"y":null}}}]', '[{}]'),
    case('{}', ('JSON.SET', KEY, '$.a.b', '[1.5,2.5,3.5]', 'FPHA', 'FP32'),
         OK, NIL, '[{"a":{"b":[1.5,2.5,3.5]}}]', '[{}]'),

    # ---------------- MAX_DEPTH, nothing half-created ----------------
    case('{"keep":1}', ('JSON.SET', KEY, DEEP, '5'),
         ERR('recursion limit exceeded'), NIL, '[{"keep":1}]', '[{"keep":1}]'),
    case('{"keep":1}', ('JSON.MERGE', KEY, DEEP, '5'),
         ERR('recursion limit exceeded'), NIL, '[{"keep":1}]', '[{"keep":1}]'),
    case(None, ('JSON.SET', KEY, DEEP, '5'),
         ERR('recursion limit exceeded'),
         ERR('new objects must be created at the root')),
    case(None, ('JSON.MSET', KEY, DEEP, '5'),
         ERR('recursion limit exceeded'),
         ERR('new objects must be created at the root')),
    # JSON.MSET plans in its second pass, once earlier triplets have been
    # written, so it cannot raise this as an error without applying some of
    # them. It reports the same way it reports any path it could not write:
    # nil, exactly as `apply_updates` already does for an over-deep write.
    case('{"keep":1}', ('JSON.MSET', KEY, DEEP, '5'),
         NIL, NIL, '[{"keep":1}]', '[{"keep":1}]'),
]


def test_all_cases_with_auto_create_enabled():
    env = _env(True)
    env.expect('CONFIG', 'GET', 'json-auto-create-deep-paths').equal(
        ['json-auto-create-deep-paths', 'yes'])
    for c in CASES:
        _check(env, c, c.on, c.doc_on, c.doc2_on, 'ON')


def test_config_set_toggles_at_runtime():
    env = _env(False)
    env.expect('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes').ok()
    env.expect('CONFIG', 'GET', 'json-auto-create-deep-paths').equal(
        ['json-auto-create-deep-paths', 'yes'])
    for c in CASES:
        _check(env, c, c.on, c.doc_on, c.doc2_on, 'ON')
    env.expect('CONFIG', 'SET', 'json-auto-create-deep-paths', 'no').ok()
    for c in CASES:
        _check(env, c, c.off, c.doc_off, c.doc2_off, 'OFF')


def test_all_cases_with_auto_create_disabled():
    """The disabled column is the regression guard for today's behavior."""
    env = _env(False)
    env.expect('CONFIG', 'GET', 'json-auto-create-deep-paths').equal(
        ['json-auto-create-deep-paths', 'no'])
    for c in CASES:
        _check(env, c, c.off, c.doc_off, c.doc2_off, 'OFF')


def test_numincrby_creates_under_resp3():
    """The seed lands above the RESP2/RESP3 split in `json_num_op`, so the two
    protocols differ only in the shape of the reply, never in what was created.
    """
    env = _env(True, protocol=3)
    env.expect('JSON.SET', KEY, '$', '{"a":{}}').ok()
    env.expect('JSON.NUMINCRBY', KEY, '$.a.b', '5').equal([5])
    env.expect('JSON.GET', KEY, '$').equal('[{"a":{"b":5}}]')


#: One creating write per command, each into a branch of its own. The first one
#: builds KEY from nothing, and JSON.MSET builds KEY2 the same way.
CREATING_WRITES = (
    (('JSON.SET', KEY, '$.set.a.b', '1'), OK),
    (('JSON.MSET', KEY, '$.mset.a.b', '2', KEY2, '$.other.a', '3'), OK),
    (('JSON.MERGE', KEY, '$.merge.a.b', '{"c":4}'), OK),
    (('JSON.ARRAPPEND', KEY, '$.arr.a.b', '5'), [1]),
    (('JSON.ARRINSERT', KEY, '$.ins.a.b', '0', '6'), [1]),
    (('JSON.NUMINCRBY', KEY, '$.num.a.b', '7'), '[7]'),
    (('JSON.STRAPPEND', KEY, '$.str.a.b', '"x"'), [1]),
)
CREATED_DOC = {'set': {'a': {'b': 1}}, 'mset': {'a': {'b': 2}}, 'merge': {'a': {'b': {'c': 4}}},
               'arr': {'a': {'b': [5]}}, 'ins': {'a': {'b': [6]}}, 'num': {'a': {'b': 7}},
               'str': {'a': {'b': 'x'}}}
CREATED_DOC2 = {'other': {'a': 3}}


def _assert_created_docs(env, message):
    env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), CREATED_DOC, message=message)
    env.assertEqual(json.loads(env.cmd('JSON.GET', KEY2)), CREATED_DOC2, message=message)


def test_creation_replies_under_resp3():
    env = _env(True, protocol=3)
    env.cmd('DEL', KEY, KEY2)
    for args, reply in CREATING_WRITES:
        # RESP2 answers a JSONPath NUMINCRBY with a JSON string, RESP3 with an array.
        expected = json.loads(reply) if args[0] == 'JSON.NUMINCRBY' else reply
        env.expect(*args).equal(expected)
    _assert_created_docs(env, 'RESP3')


def _wait_aof_rewrite(env, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        info = env.cmd('INFO', 'persistence')
        if not info['aof_rewrite_in_progress'] and not info['aof_rewrite_scheduled']:
            env.assertEqual(info['aof_last_bgrewrite_status'], 'ok')
            return
        time.sleep(0.1)
    env.assertTrue(False, message='AOF rewrite did not finish')


def _turn_aof_on(env):
    """Turns AOF on in an empty dir of its own and returns the old dir. The
    default appendonly.aof would sit in the log dir, which tests in parallel
    workers share, so they would load and delete each other's files.
    The server's log moves to that dir as well while AOF is on, since Redis
    reopens the log file by its relative name, so the dir is printed.
    """
    old_dir = env.cmd('CONFIG', 'GET', 'dir')[1]
    aof_dir = tempfile.mkdtemp(prefix='aof-', dir=old_dir)
    env.debugPrint(f'AOF dir, and the server log while AOF is on: {aof_dir}', force=True)
    env.cmd('CONFIG', 'SET', 'dir', aof_dir)
    env.cmd('CONFIG', 'SET', 'appendonly', 'yes')
    return old_dir


def _turn_aof_off(env, old_dir):
    env.cmd('CONFIG', 'SET', 'appendonly', 'no')
    env.cmd('CONFIG', 'SET', 'dir', old_dir)


def test_created_documents_survive_aof_replay():
    """The AOF records each write verbatim, so a replay re-runs it and has to
    create the same levels again. RedisJSON has no aof_rewrite callback, so a
    rewrite keeps the RDB preamble: the writes before it reload from the RDB
    part, the writes after it replay from the incremental file.
    """
    env = _env(True)
    env.skipOnCluster()
    env.cmd('DEL', KEY, KEY2)
    enabled_here = not env.useAof
    if enabled_here:
        old_dir = _turn_aof_on(env)
    try:
        _wait_aof_rewrite(env)
        half = len(CREATING_WRITES) // 2
        for args, reply in CREATING_WRITES[:half]:
            env.expect(*args).equal(reply)
        env.cmd('BGREWRITEAOF')
        _wait_aof_rewrite(env)
        for args, reply in CREATING_WRITES[half:]:
            env.expect(*args).equal(reply)
        _assert_created_docs(env, 'before LOADAOF')
        env.cmd('DEBUG', 'LOADAOF')
        _assert_created_docs(env, 'after LOADAOF')
    finally:
        if enabled_here:
            _turn_aof_off(env, old_dir)


def test_aof_replay_after_turning_config_off():
    """The AOF holds the creating commands, not their result, so a replay after
    the config is turned off creates nothing and the created levels are gone. A
    rewrite after the change stores the documents themselves (the RDB
    preamble), so they survive the replay.
    """
    env = _env(True)
    env.skipOnCluster()
    enabled_here = not env.useAof
    if enabled_here:
        old_dir = _turn_aof_on(env)
    try:
        for rewrite in (False, True):
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
            env.cmd('DEL', KEY, KEY2)
            # Start from a fresh base, so the replay holds only the writes below.
            _wait_aof_rewrite(env)
            env.cmd('BGREWRITEAOF')
            _wait_aof_rewrite(env)
            for key in (KEY, KEY2):
                env.expect('JSON.SET', key, '$', '{}').ok()
            for args, reply in CREATING_WRITES:
                env.expect(*args).equal(reply)
            env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'no')
            if rewrite:
                env.cmd('BGREWRITEAOF')
                _wait_aof_rewrite(env)
            env.cmd('DEBUG', 'LOADAOF')
            if rewrite:
                _assert_created_docs(env, 'rewritten after turning it off')
            else:
                for key in (KEY, KEY2):
                    env.expect('JSON.GET', key).equal('{}')
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes')
        if enabled_here:
            _turn_aof_off(env, old_dir)


def test_creation_notifies_once():
    """Creating the missing levels is part of one write, so it fires the
    command's usual keyspace event once, and a write that creates nothing fires
    none. RediSearch indexes JSON documents through these events.
    """
    env = _env(True)
    env.skipOnCluster()
    con = env.getConnection()
    con.execute_command('DEL', KEY, KEY2)
    con.execute_command('CONFIG', 'SET', 'notify-keyspace-events', 'KEA')
    try:
        with con.pubsub() as pubsub:
            pubsub.psubscribe('__keyevent@0__:*')
            env.assertEqual(pubsub.get_message(timeout=1)['type'], 'psubscribe')

            def events():
                # The marker's event comes after every event of the command before it.
                con.execute_command('SET', 'mark{s}', '1')
                received = []
                while (msg := pubsub.get_message(timeout=5))['data'] != 'mark{s}':
                    received.append((msg['channel'].split(':', 1)[1], msg['data']))
                return received

            for args, _ in CREATING_WRITES:
                con.execute_command(*args)
                keys = (KEY, KEY2) if args[0] == 'JSON.MSET' else (KEY,)
                env.assertEqual(events(), [(args[0].lower(), key) for key in keys], message=args)

            # A scalar in the way, or XX, leaves nothing to create.
            con.execute_command('JSON.SET', KEY, '$', '{"s":3}')
            events()
            for args, reply in (
                (('JSON.SET', KEY, '$.s.a.b', '1'), NIL),
                (('JSON.SET', KEY, '$.x.a.b', '1', 'XX'), NIL),
                (('JSON.MSET', KEY, '$.s.a.b', '1'), NIL),
                (('JSON.MERGE', KEY, '$.s.a.b', '1'), NIL),
                (('JSON.ARRAPPEND', KEY, '$.s.a.b', '1'), []),
                (('JSON.ARRINSERT', KEY, '$.s.a.b', '0', '1'), []),
                (('JSON.NUMINCRBY', KEY, '$.s.a.b', '1'), '[]'),
                (('JSON.STRAPPEND', KEY, '$.s.a.b', '"x"'), []),
            ):
                env.assertEqual(con.execute_command(*args), reply, message=args)
                env.assertEqual(events(), [], message=args)
            env.assertEqual(con.execute_command('JSON.GET', KEY), '{"s":3}')
    finally:
        con.execute_command('CONFIG', 'SET', 'notify-keyspace-events', '')
        con.execute_command('DEL', 'mark{s}')


AUTO_CREATE_LIB = """#!lua name=auto_create
redis.register_function('auto_create_incr', function(keys)
    return redis.call('JSON.NUMINCRBY', keys[1], '$.fn.n', '4')
end)
"""


def test_creation_in_transactions_and_scripts_replicates():
    """A creating write inside MULTI/EXEC, a Lua script or a function still
    replicates verbatim, so the replica creates the same levels.
    """
    env = _env(True)
    if not env.useSlaves:
        env.skip()
    env.skipOnCluster()
    con = env.getConnection()
    con.execute_command('DEL', KEY)
    with con.pipeline(transaction=True) as pipe:
        pipe.execute_command('JSON.SET', KEY, '$.multi.a', '1')
        pipe.execute_command('JSON.ARRAPPEND', KEY, '$.multi.b.arr', '2')
        pipe.execute_command('JSON.NUMINCRBY', KEY, '$.multi.c.n', '3')
        env.assertEqual(pipe.execute(), [OK, [1], '[3]'])
    env.assertEqual(con.execute_command(
        'EVAL', "return redis.call('JSON.MERGE', KEYS[1], '$.lua.a', '{\"b\":3}')", 1, KEY), OK)
    con.execute_command('FUNCTION', 'LOAD', 'REPLACE', AUTO_CREATE_LIB)
    try:
        env.assertEqual(con.execute_command('FCALL', 'auto_create_incr', 1, KEY), '[4]')
    finally:
        con.execute_command('FUNCTION', 'DELETE', 'auto_create')

    expected = {'multi': {'a': 1, 'b': {'arr': [2]}, 'c': {'n': 3}}, 'lua': {'a': {'b': 3}}, 'fn': {'n': 4}}
    env.assertEqual(json.loads(con.execute_command('JSON.GET', KEY)), expected)
    con.execute_command('WAIT', '1', '10000')
    env.assertEqual(json.loads(env.getSlaveConnection().execute_command('JSON.GET', KEY)), expected)


def test_created_document_survives_rdb_reload():
    env = _env(True)
    env.skipOnCluster()
    if env.useAof:
        env.skip()
    env.expect('JSON.SET', KEY, '$.a.b.c', '5').ok()
    # A seeded leaf is a normal value once created, so it has to survive too.
    env.expect('JSON.ARRAPPEND', KEY, '$.a.b.arr', '1').equal([1])
    for _ in env.retry_with_rdb_reload():
        env.assertExists(KEY)
        env.expect('JSON.GET', KEY, '$').equal('[{"a":{"b":{"c":5,"arr":[1]}}}]')


def test_created_paths_replicate():
    """`apply_changes` replicates verbatim, so the replica re-runs the command
    and has to auto-create the structure itself. That converges only because
    both nodes were loaded with the config on -- a mismatched pair is
    divergent by design (R5), see test_config_set_is_not_replicated.
    """
    env = _env(True)
    if not env.useSlaves:
        env.skip()
    env.skipOnCluster()

    # An absent key, built entirely from the path, plus a seeded leaf under it.
    env.expect('JSON.SET', KEY, '$.a.b.c', '5').ok()
    env.expect('JSON.ARRAPPEND', KEY, '$.a.b.arr', '1').equal([1])

    env.cmd('WAIT', '1', '10000')
    replica = env.getSlaveConnection()
    env.assertEqual(replica.execute_command('JSON.GET', KEY, '$'),
                    '[{"a":{"b":{"c":5,"arr":[1]}}}]')

    env.expect('JSON.SET', KEY, '$', '{"a":{}}').ok()
    env.expect('JSON.ARRAPPEND', KEY, '$[?(@ == {})].n', '1').equal([1])
    env.cmd('WAIT', '1', '10000')
    env.assertEqual(replica.execute_command('JSON.GET', KEY, '$'), '[{"a":{"n":[1]}}]')


def test_config_set_is_not_replicated():
    """CONFIG SET changes only the node it runs on, but writes reach the replica
    verbatim. A replica left off refuses the creation, and the two diverge (the
    warning in module.conf). On an existing key the replica answers nil, so there
    is no error. On a missing key it fails the write with "new objects must be
    created at the root" and never creates the key.
    """
    env = _env(False)
    if not env.useSlaves:
        env.skip()
    env.skipOnCluster()
    env.cmd('DEL', KEY, KEY2)
    replica = env.getSlaveConnection()
    env.expect('CONFIG', 'SET', 'json-auto-create-deep-paths', 'yes').ok()
    try:
        env.assertEqual(replica.execute_command('CONFIG', 'GET', 'json-auto-create-deep-paths'),
                        ['json-auto-create-deep-paths', 'no'])
        env.expect('JSON.SET', KEY, '$', '{}').ok()
        # Once the replica has this, the next write reaches it as a command,
        # not inside the full-sync RDB.
        env.expect('WAIT', '1', '10000').equal(1)
        errors = replica.execute_command('INFO', 'stats')['unexpected_error_replies']
        env.expect('JSON.SET', KEY, '$.a.b.c', '1').ok()
        env.expect('JSON.SET', KEY2, '$.a.b', '1').ok()
        env.expect('WAIT', '1', '10000').equal(1)
        env.expect('JSON.GET', KEY).equal('{"a":{"b":{"c":1}}}')
        env.assertEqual(replica.execute_command('JSON.GET', KEY), '{}')
        env.expect('JSON.GET', KEY2).equal('{"a":{"b":1}}')
        env.assertEqual(replica.execute_command('EXISTS', KEY2), 0)
        # Only the missing key's write failed on the replica.
        env.assertEqual(replica.execute_command('INFO', 'stats')['unexpected_error_replies'], errors + 1)
    finally:
        env.cmd('CONFIG', 'SET', 'json-auto-create-deep-paths', 'no')


def _nested(depth):
    """A chain of `depth` single-key objects, innermost first."""
    node = {}
    for _ in range(depth):
        node = {'d': node}
    return node


def test_array_creation_checks_operand_depth_before_writing():
    env = _env(True)
    value = json.dumps(_nested(125))
    for path in ('$.a.b.c', '.a.b.c'):
        for command, args in (('JSON.ARRAPPEND', (value,)),
                              ('JSON.ARRINSERT', ('0', value))):
            env.expect('JSON.SET', KEY, '$', '{}').ok()
            env.expect(command, KEY, path, *args).raiseError().contains('recursion limit exceeded')
            env.expect('JSON.GET', KEY, '$').equal('[{}]')


def test_seeded_arrays_handle_typed_array_conversion():
    env = _env(True)
    for fpha in ('FP16', 'FP32', 'FP64'):
        for operand in (1e100, 'text', None, {'n': 1}, [1, 2]):
            for command in ('JSON.ARRAPPEND', 'JSON.ARRINSERT'):
                env.expect('JSON.SET', KEY, '$',
                           '{"new":{},"typed":{"a":[1.0,2.0]}}', 'FPHA', fpha).ok()
                args = ('0', json.dumps(operand)) if command == 'JSON.ARRINSERT' else (json.dumps(operand),)
                env.expect(command, KEY, "$['new','typed'].a", *args).equal([1, 3])
                typed = [operand, 1, 2] if command == 'JSON.ARRINSERT' else [1, 2, operand]
                env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)),
                                {'new': {'a': [operand]}, 'typed': {'a': typed}})


def test_seeded_commands_preserve_filter_targets():
    env = _env(True)
    for command, args, reply, value in (
            ('JSON.ARRAPPEND', ('1',), 1, [1]),
            ('JSON.ARRINSERT', ('0', '1'), 1, [1]),
            ('JSON.NUMINCRBY', ('5',), 5, 5),
            ('JSON.STRAPPEND', ('"hi"',), 2, 'hi')):
        for path in ('$[?(@ == {})].n', '.[?(@ == {})].n'):
            env.expect('JSON.SET', KEY, '$', '{"a":{}}').ok()
            expected = [reply] if path.startswith('$') else reply
            if command == 'JSON.NUMINCRBY':
                expected = json.dumps(expected)
            env.expect(command, KEY, path, *args).equal(expected)
            env.expect('JSON.GET', KEY, '$').equal(
                json.dumps([{'a': {'n': value}}], separators=(',', ':')))

    env.expect('JSON.SET', KEY, '$', '{"a":{},"b":{"n":"wrong"},"c":{"n":[2]}}').ok()
    env.expect('JSON.ARRAPPEND', KEY, "$['a','b','c','a'].n", '1').equal([1, None, 2, 2])
    env.expect('JSON.GET', KEY, '$').equal(
        '[{"a":{"n":[1,1]},"b":{"n":"wrong"},"c":{"n":[2,1]}}]')


def test_mset_dynamic_paths_see_earlier_creations():
    env = _env(True)
    for first_path, first_value, path, expected in (
        ('$.a', '{}', '$.*.b', {'a': {'b': 2}}),
        ('$.a', '{"tag":1}', '$[?(@.tag==1)].b', {'a': {'tag': 1, 'b': 2}}),
        ('$.a', '[{}]', '$.a[*].b', {'a': [{'b': 2}]}),
        ('$.a', '{}', "$['a','missing'].b", {'a': {'b': 2}}),
        ('$', '{"a":{}}', '$.*.b', {'a': {'b': 2}}),
    ):
        for existing in (False, True):
            env.cmd('DEL', KEY)
            if existing:
                env.expect('JSON.SET', KEY, '$', '{}').ok()
            env.expect('JSON.MSET', KEY, first_path, first_value, KEY, path, '2').ok()
            env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)


def test_mset_deferred_paths_preserve_validation():
    env = _env(True)
    for path, value, error in (
        ('$[', '2', 'Error occurred at position'),
        ('$.a + 1', '2', 'computed/projection'),
        ('$.*.b', '{', 'EOF'),
    ):
        env.expect('JSON.SET', KEY, '$', '{}').ok()
        env.expect('JSON.MSET', KEY, '$.a', '{}', KEY, path, value).raiseError().contains(error)
        env.expect('JSON.GET', KEY, '$').equal('[{}]')

    for existing in (False, True):
        env.expect('JSON.SET', KEY, '$', '{}').ok()
        env.cmd('DEL', KEY2)
        if existing:
            env.expect('JSON.SET', KEY2, '$', '{}').ok()
        error = 'wrong static path' if existing else 'new objects must be created at the root'
        env.expect('JSON.MSET', KEY, '$.a', '{}', KEY2, '$.*.b', '2').raiseError().contains(error)
        env.expect('JSON.GET', KEY, '$').equal('[{}]')
        env.expect('JSON.GET', KEY2, '$').equal('[{}]' if existing else None)


def test_mset_deferred_path_without_targets_returns_nil():
    env = _env(True)
    for existing in (False, True):
        env.cmd('DEL', KEY)
        if existing:
            env.expect('JSON.SET', KEY, '$', '{}').ok()
        env.expect('JSON.MSET', KEY, '$.a', '1', KEY, '$.*.b', '2',
                   KEY, '$.after', '3').equal(None)
        env.expect('JSON.GET', KEY, '$').equal('[{"a":1,"after":3}]')


def test_mset_disabled_preserves_original_targets():
    env = _env(False)
    env.expect('JSON.SET', KEY, '$', '{"a":{"x":1}}').ok()
    env.expect('JSON.MSET', KEY, '$.a.x', '2', KEY, '$[?(@.x==1)].x', '3').ok()
    env.expect('JSON.GET', KEY, '$').equal('[{"a":{"x":3}}]')
    env.expect('JSON.SET', KEY, '$', '{"a":{}}').ok()
    env.expect('JSON.MSET', KEY, '$.a', '{"b":1}', KEY, '$.a.b', '2').equal(None)
    env.expect('JSON.GET', KEY, '$').equal('[{"a":{"b":1}}]')


def test_set_disabled_preserves_depth_failure_reply():
    env = _env(False)
    env.expect('JSON.SET', KEY, '$', '{}').ok()
    env.expect('JSON.SET', KEY, '$.a', json.dumps(_nested(126))).equal(None)
    env.expect('JSON.GET', KEY, '$').equal('[{}]')


def test_set_nx_dynamic_retry_is_noop():
    env = _env(True)
    for path in ('$.*.n', "$['a','b'].n", '$[?(@.enabled==true)].n', '$..n'):
        env.expect('JSON.SET', KEY, '$',
                   '{"a":{"enabled":true},"b":{"enabled":true,"n":1}}').ok()
        env.expect('JSON.SET', KEY, path, '5', 'NX').ok()
        before = env.cmd('JSON.GET', KEY)
        env.expect('JSON.SET', KEY, path, '99', 'NX').equal(None)
        env.expect('JSON.GET', KEY).equal(before)

    # No existing or creatable target still follows the legacy path validation.
    env.expect('JSON.SET', KEY, '$.missing[*].n', '5', 'NX') \
       .raiseError().contains('wrong static path')


def test_set_nx_disabled_preserves_dynamic_path_error():
    env = _env(False)
    env.expect('JSON.SET', KEY, '$', '{"a":{"n":1}}').ok()
    env.expect('JSON.SET', KEY, '$.*.n', '5', 'NX') \
       .raiseError().contains('wrong static path')
    env.expect('JSON.GET', KEY).equal('{"a":{"n":1}}')


def test_merge_partial_changes_replicate_on_error():
    env = _env(True)
    env.skipOnCluster()
    env.cmd('CONFIG', 'SET', 'notify-keyspace-events', 'KEA')
    try:
        with env.getConnection().pubsub() as pubsub:
            pubsub.subscribe('__keyevent@0__:json.merge')
            env.assertEqual(pubsub.get_message(timeout=1)['type'], 'subscribe')
            env.expect('JSON.SET', KEY, '$', '{"0":{"0":3},"other":{}}').ok()
            if env.useSlaves:
                env.cmd('WAIT', '1', '10000')

            # The ancestor merge turns $.0.0 into a typed-array element, which
            # cannot be merged. The new other.0 branch was already attached.
            env.expect('JSON.MERGE', KEY, "$..['0']", '[1,2]') \
               .raiseError().contains('bad object type')
            expected = '{"0":[1,2],"other":{"0":[1,2]}}'
            env.expect('JSON.GET', KEY).equal(expected)
            event = pubsub.get_message(timeout=1)
            env.assertEqual(None if event is None else event['data'], KEY)
            if env.useSlaves:
                env.cmd('WAIT', '1', '10000')
                env.assertEqual(env.getSlaveConnection().execute_command('JSON.GET', KEY), expected)
    finally:
        env.cmd('CONFIG', 'SET', 'notify-keyspace-events', '')


def test_set_and_merge_preserve_existing_target_depth_replies():
    """Existing-target failures keep the legacy nil reply; preparation errors
    for missing branches are rejected before anything is attached.
    """
    env = _env(True)
    value = json.dumps(_nested(126))
    for command in ('JSON.SET', 'JSON.MERGE'):
        env.expect('JSON.SET', KEY, '$', '{"a":0}').ok()
        env.expect(command, KEY, '$.a', value).equal(None)
        env.expect('JSON.GET', KEY).equal('{"a":0}')
        env.expect(command, KEY, '$.missing', value) \
           .raiseError().contains('recursion limit exceeded')
        env.expect('JSON.GET', KEY).equal('{"a":0}')


def test_creation_failure_preserves_independent_existing_targets():
    env = _env(True)
    for command in ('JSON.SET', 'JSON.MERGE'):
        env.expect('JSON.SET', KEY, '$',
                   '{"existing":{"a":{"a":1}},"missing":{"a":{}}}').ok()
        before = env.cmd('JSON.GET', KEY)
        env.expect(command, KEY, '$..a.a', '5') \
           .raiseError().contains('bad object type')
        env.expect('JSON.GET', KEY).equal(before)


def test_mset_preparation_failure_skips_all_targets_in_triplet():
    env = _env(True)
    for initial, path, value in (
        ({'existing': {'a': {'a': 1}}, 'missing': {'a': {}}}, '$..a.a', 5),
        ({'shallow': {'n': 1}, 'deep': _nested(70)}, '$..n', _nested(60)),
    ):
        env.expect('JSON.SET', KEY, '$', json.dumps(initial)).ok()
        env.expect('JSON.MSET', KEY, path, json.dumps(value)).equal(None)
        env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), initial)
        if env.useSlaves and not env.isCluster():
            env.cmd('WAIT', '1', '10000')
            env.assertEqual(json.loads(env.getSlaveConnection().execute_command('JSON.GET', KEY)), initial)

        # A failed triplet leaves its existing targets alone without undoing
        # an earlier triplet or preventing a later one on the same key.
        env.expect('JSON.SET', KEY, '$', json.dumps(initial)).ok()
        env.expect('JSON.MSET', KEY, '$.before', '1', KEY, path, json.dumps(value),
                   KEY, '$.after', '2').equal(None)
        expected = dict(initial, before=1, after=2)
        env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)
        if env.useSlaves and not env.isCluster():
            env.cmd('WAIT', '1', '10000')
            env.assertEqual(json.loads(env.getSlaveConnection().execute_command('JSON.GET', KEY)), expected)


def test_set_replacements_discard_descendant_creations():
    env = _env(True)
    for command in ('JSON.SET', 'JSON.MSET'):
        for initial, expected in (
            ({'a': {'a': {}}}, {'a': {'a': 5}}),
            ({'a': {'a': {}}, 'branch': {}},
             {'a': {'a': 5}, 'branch': {'a': {'a': 5}}}),
            ({'a': 0, 'items': [{'a': {'a': {}}}, {}]},
             {'a': 0, 'items': [{'a': {'a': 5}}, {'a': {'a': 5}}]}),
        ):
            env.expect('JSON.SET', KEY, '$', json.dumps(initial)).ok()
            env.expect(command, KEY, '$..a.a', '5').ok()
            env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)
            if env.useSlaves and not env.isCluster():
                env.cmd('WAIT', '1', '10000')
                env.assertEqual(json.loads(env.getSlaveConnection().execute_command('JSON.GET', KEY)), expected)


def test_merge_replacements_discard_descendant_creations():
    env = _env(True)
    for patch in (5, 1.5, True, 'value', [1, 2], None):
        for initial, expected in (
            ({'a': {'a': {}}}, {'a': {'a': patch}}),
            ({'a': {'a': {}}, 'branch': {}},
             {'a': {'a': patch}, 'branch': {'a': {'a': patch}}}),
        ):
            env.expect('JSON.SET', KEY, '$', json.dumps(initial)).ok()
            env.expect('JSON.MERGE', KEY, '$..a.a', json.dumps(patch)).ok()
            env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)


def test_merge_and_nx_keep_descendant_creations():
    env = _env(True)
    descendants = {'a': {'n': 5, 'a': {'n': 5}}}
    for args, expected in (
        (('JSON.MERGE', KEY, '$..a.a', '{"n":5}'),
         {'a': {'a': dict(descendants, n=5)}}),
        (('JSON.SET', KEY, '$..a.a', '{"n":5}', 'NX'),
         {'a': {'a': descendants}}),
    ):
        env.expect('JSON.SET', KEY, '$', '{"a":{"a":{}}}').ok()
        env.expect(*args).ok()
        env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)


def test_overlapping_creation_sites():
    env = _env(True)
    for command in ('JSON.SET', 'JSON.MSET', 'JSON.MERGE', 'JSON.ARRAPPEND',
                    'JSON.ARRINSERT', 'JSON.NUMINCRBY', 'JSON.STRAPPEND'):
        env.expect('JSON.SET', KEY, '$', '{"a":{}}').ok()
        args = [command, KEY, '$..a.a.b']
        if command == 'JSON.ARRINSERT':
            args.append('0')
        args.append('"x"' if command == 'JSON.STRAPPEND' else '5')
        reply = env.cmd(*args)
        value = [5] if command in ('JSON.ARRAPPEND', 'JSON.ARRINSERT') else (
            'x' if command == 'JSON.STRAPPEND' else 5)
        env.assertEqual(reply, OK if command in ('JSON.SET', 'JSON.MSET', 'JSON.MERGE')
                        else [1, 1] if command in ('JSON.ARRAPPEND', 'JSON.ARRINSERT', 'JSON.STRAPPEND')
                        else '[5,5]')
        expected = {'a': {'a': {'b': value, 'a': {'b': value}}}}
        env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)
        if env.useSlaves and not env.isCluster():
            env.cmd('WAIT', '1', '10000')
            env.assertEqual(json.loads(env.getSlaveConnection().execute_command('JSON.GET', KEY)), expected)


def test_overlapping_creations_replace_conflicting_leaf_fields():
    env = _env(True)
    for command in ('JSON.SET', 'JSON.MSET', 'JSON.MERGE'):
        for leaf in ({'a': 1, 'keep': 2}, {'a': {'old': 1}, 'keep': 2}):
            env.expect('JSON.SET', KEY, '$', '{"a":{}}').ok()
            env.expect(command, KEY, '$..a.a', json.dumps(leaf)).ok()
            env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)),
                            {'a': {'a': {'a': leaf, 'keep': 2}}})


def test_increment_overflow_does_not_leave_seeds():
    env = _env(True)
    for doc, path, increment in (
        ('{"p":{"n":1e308},"q":{}}', '$.*.n', '1e308'),
        ('{"q":{},"p":{"n":9223372036854775807}}', '$.*.n', '1'),
        ('{"p":{"n":9223372036854775806},"q":{}}', "$['p','p','q'].n", '1'),
    ):
        env.expect('JSON.SET', KEY, '$', doc).ok()
        before = env.cmd('JSON.GET', KEY)
        env.expect('JSON.NUMINCRBY', KEY, path, increment).raiseError()
        env.expect('JSON.GET', KEY).equal(before)
        if env.useSlaves and not env.isCluster():
            env.cmd('WAIT', '1', '10000')
            env.assertEqual(env.getSlaveConnection().execute_command('JSON.GET', KEY), before)


def test_incompatible_overlapping_creations_leave_document_unchanged():
    env = _env(True)
    for command in ('JSON.SET', 'JSON.MSET', 'JSON.MERGE', 'JSON.ARRAPPEND',
                    'JSON.ARRINSERT', 'JSON.NUMINCRBY', 'JSON.STRAPPEND'):
        env.expect('JSON.SET', KEY, '$', '{"a":{}}').ok()
        args = [command, KEY, '$..a.a']
        if command == 'JSON.ARRINSERT':
            args.append('0')
        args.append('"x"' if command == 'JSON.STRAPPEND' else '5')
        if command == 'JSON.MSET':
            env.expect(*args).equal(None)
        else:
            env.expect(*args).raiseError().contains('bad object type')
        env.expect('JSON.GET', KEY).equal('{"a":{}}')


def test_merge_disabled_rejects_typed_array_parent():
    env = _env(False)
    env.expect('JSON.SET', KEY, '$', '[1,2]').ok()
    env.expect('JSON.MERGE', KEY, '$[0].a', '5').raiseError().contains('bad object type')
    env.expect('JSON.GET', KEY).equal('[1,2]')


def test_merge_enabled_preserves_typed_array_parent():
    env = _env(True)
    env.expect('JSON.SET', KEY, '$', '[1,2]').ok()
    env.expect('JSON.MERGE', KEY, '$[0].a', '5').equal(None)
    env.expect('JSON.GET', KEY).equal('[1,2]')


def test_merge_enabled_preserves_scalar_parent():
    env = _env(True)
    env.expect('JSON.SET', KEY, '$', '{"a":3}').ok()
    env.expect('JSON.MERGE', KEY, '$.a.b', '5').equal(None)
    env.expect('JSON.GET', KEY).equal('{"a":3}')


def test_merge_disabled_preserves_scalar_parent_reply():
    env = _env(False)
    env.expect('JSON.SET', KEY, '$', '{"a":3}').ok()
    env.expect('JSON.MERGE', KEY, '$.a.b', '5').equal(None)
    env.expect('JSON.GET', KEY).equal('{"a":3}')


def test_multi_site_creation_is_all_or_nothing():
    """A path can match at several depths at once, and only the deepest match
    may blow the nesting limit. The shallower sites must not be written anyway:
    the command errors out before `apply_changes`, so those writes would stay on
    the primary alone, unreplicated and unannounced.
    """
    env = _env(True)
    doc = json.dumps({'s': {}, 'deep': _nested(70)}, separators=(',', ':'))
    suffix = '.'.join('x%d' % i for i in range(60))

    env.expect('JSON.SET', KEY, '$', doc).ok()
    env.expect('JSON.SET', KEY, '$..*.' + suffix, '5') \
       .raiseError().contains('recursion limit exceeded')
    # `$.s` is shallow enough to take the chain on its own, and is the site that
    # used to be written before the deep one failed.
    env.expect('JSON.GET', KEY, '$.s').equal('[{}]')
    env.expect('JSON.GET', KEY, '$').equal('[%s]' % doc)


def test_impossible_suffix_preserves_depth_and_no_write_replies():
    env = _env(True)
    suffix = '.'.join('x%d' % i for i in range(1500))
    doc = json.dumps({'p%d' % i: {} for i in range(64)}, separators=(',', ':'))
    for command in ('JSON.SET', 'JSON.MSET', 'JSON.MERGE', 'JSON.ARRAPPEND',
                    'JSON.ARRINSERT', 'JSON.NUMINCRBY', 'JSON.STRAPPEND'):
        for prefix, source, creatable in (
            ('$..*', doc, True),
            ('$.missing[*]', doc, False),
            ('$.*', '{"a":{"x0":1},"b":3}', False),
        ):
            env.expect('JSON.SET', KEY, '$', source).ok()
            before = env.cmd('JSON.GET', KEY)
            args = [command, KEY, prefix + '.' + suffix]
            if command == 'JSON.ARRINSERT':
                args.append('0')
            args.append('"x"' if command == 'JSON.STRAPPEND' else '5')
            reply = env.expect(*args)
            if creatable:
                if command == 'JSON.MSET':
                    reply.equal(None)
                else:
                    reply.raiseError().contains('recursion limit exceeded')
            elif command in ('JSON.SET', 'JSON.MSET', 'JSON.MERGE'):
                reply.raiseError().contains('wrong static path')
            else:
                reply.equal('[]' if command == 'JSON.NUMINCRBY' else [])
            env.expect('JSON.GET', KEY).equal(before)


def test_mset_depth_failure_preserves_other_triplets():
    env = _env(True)
    env.expect('JSON.SET', KEY, '$', '{}').ok()
    env.expect('JSON.MSET', KEY, '$.before', '1', KEY, DEEP, '5',
               KEY, '$.after', '2').equal(None)
    expected = {'before': 1, 'after': 2}
    env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)
    if env.useSlaves and not env.isCluster():
        env.cmd('WAIT', '1', '10000')
        env.assertEqual(json.loads(env.getSlaveConnection().execute_command('JSON.GET', KEY)), expected)

    env.expect('JSON.MSET', KEY, '$.before', '3', KEY, DEEP, '5',
               KEY, '$.before + 1', '2').raiseError().contains('computed/projection expressions')
    env.assertEqual(json.loads(env.cmd('JSON.GET', KEY)), expected)


def test_mset_does_not_notify_when_nothing_was_written():
    """`JSON.MSET` cannot raise a write it failed to make as an error -- earlier
    triplets are already applied by then -- so it reports nil. It must not also
    announce a change that never happened.
    """
    env = _env(True)
    env.skipOnCluster()
    with env.getClusterConnectionIfNeeded() as r:
        r.execute_command('CONFIG', 'SET', 'notify-keyspace-events', 'KEA')
        pubsub = r.pubsub()
        pubsub.psubscribe('__key*')
        time.sleep(1)
        env.assertEqual('psubscribe', pubsub.get_message(timeout=1)['type'])

        env.assertEqual('OK', r.execute_command('JSON.SET', KEY, '$', '{"keep":1}'))
        env.assertEqual('json.set', pubsub.get_message(timeout=1)['data'])
        env.assertEqual(KEY, pubsub.get_message(timeout=1)['data'])

        # Too deep to create, on a key that exists: nil, and no event.
        env.assertEqual(None, r.execute_command('JSON.MSET', KEY, DEEP, '5'))
        env.assertEqual(None, pubsub.get_message(timeout=1))
        env.assertEqual('[{"keep":1}]', r.execute_command('JSON.GET', KEY, '$'))


def test_arrinsert_validates_existing_depth_before_seeding():
    env = _env(True)
    operand = '[' * 125 + '0' + ']' * 125
    for path in ('$..y', '..y'):
        for doc in ('{"a":{"y":[]},"b":{"c":{"y":[]}}}',
                    '{"a":{},"b":{"c":{"y":[]}}}'):
            env.expect('JSON.SET', KEY, '$', doc).ok()
            env.expect('JSON.ARRINSERT', KEY, path, 0, operand).raiseError().contains('recursion limit exceeded')
            env.expect('JSON.GET', KEY).equal(doc)
    env.expect('JSON.SET', KEY, '$', '{"a":{"y":[1]},"b":{}}').ok()
    env.expect('JSON.ARRINSERT', KEY, '$.*.y', 0, '99').equal([2, 1])
    env.expect('JSON.GET', KEY).equal('{"a":{"y":[99,1]},"b":{"y":[99]}}')


def test_arrinsert_failures_preserve_replica_and_aof():
    env = _env(True)
    env.skipOnCluster()
    if not env.useSlaves and not env.useAof:
        env.skip()
        return
    deep = '[' * 125 + '0' + ']' * 125
    cases = [
        ('{"a":[1],"b":[],"c":[3]}', '$.*', 1, '99', 'index out of bounds'),
        ('{"a":[1],"b":[],"c":[3]}', '.*', -1, '99', 'index out of bounds'),
        ('{"a":[],"b":{"c":[]}}', '$..*', 0, deep, 'recursion limit exceeded'),
        ('{"a":{},"b":{"c":{"y":[]}}}', '$..y', 0, deep, 'recursion limit exceeded'),
    ]
    expected = {}
    for i, (doc, path, index, operand, error) in enumerate(cases):
        key = f'arrinsert-failure:{i}{{s}}'
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.ARRINSERT', key, path, index, operand).raiseError().contains(error)
        env.expect('JSON.GET', key).equal(doc)
        expected[key] = doc
    # A successful write after failures must still be propagated and replayed.
    key = 'arrinsert-success{s}'
    env.expect('JSON.SET', key, '$', '{"a":{"y":[1]},"b":{}}').ok()
    env.expect('JSON.ARRINSERT', key, '$.*.y', 0, '{"n":[2]}').equal([2, 1])
    expected[key] = '{"a":{"y":[{"n":[2]},1]},"b":{"y":[{"n":[2]}]}}'
    if env.useSlaves:
        env.expect('WAIT', 1, 10000).equal(1)
        replica = env.getSlaveConnection()
        for key, doc in expected.items():
            env.assertEqual(replica.execute_command('JSON.GET', key), doc)
    if env.useAof:
        env.cmd('DEBUG', 'LOADAOF')
        for key, doc in expected.items():
            env.expect('JSON.GET', key).equal(doc)


def _check_arrappend_depth_atomicity(env, auto_create):
    deep = '[' * 125 + '0' + ']' * 125
    cases = [
        ('{"a":[],"b":{"c":[]}}', '$..*'),
        ('{"a":[],"b":{"c":[]}}', '..*'),
        ('{"a":{"y":[]},"b":{"c":{"y":[]}}}', '$..y'),
        ('{"a":{},"b":{"c":{"y":[]}}}', '$..y'),
    ]
    if auto_create:
        cases.append(('{"a":{},"b":{"c":{}}}', '$..y'))
    for doc, path in cases:
        # A later operand can be the one that exceeds the limit.
        for operands in ((deep,), ('1', deep), (deep, '1')):
            env.expect('JSON.SET', KEY, '$', doc).ok()
            env.expect('JSON.ARRAPPEND', KEY, path, *operands).raiseError().contains('recursion limit exceeded')
            env.expect('JSON.GET', KEY).equal(doc)
    # The boundary just below the limit still succeeds at both depths.
    valid = '[' * 124 + '0' + ']' * 124
    env.expect('JSON.SET', KEY, '$', '{"a":[],"b":{"c":[]}}').ok()
    env.expect('JSON.ARRAPPEND', KEY, '$..*', valid).equal([1, None, 1])
    env.expect('JSON.SET', KEY, '$', '{"a":[],"b":[]}').ok()
    env.expect('JSON.ARRAPPEND', KEY, "$['a','a','b']", '1').equal([1, 2, 1])
    env.expect('JSON.GET', KEY).equal('{"a":[1,1],"b":[1]}')


def test_arrappend_depth_errors_are_atomic_auto_create_on():
    _check_arrappend_depth_atomicity(_env(True), True)


def test_arrappend_depth_errors_are_atomic_auto_create_off():
    _check_arrappend_depth_atomicity(_env(False), False)


def test_arrappend_failures_preserve_replica_and_aof():
    env = _env(True)
    env.skipOnCluster()
    if not env.useSlaves and not env.useAof:
        env.skip()
        return
    deep = '[' * 125 + '0' + ']' * 125
    expected = {}
    for i, (doc, path) in enumerate([
        ('{"a":[],"b":{"c":[]}}', '$..*'),
        ('{"a":[],"b":{"c":[]}}', '..*'),
        ('{"a":{},"b":{"c":{"y":[]}}}', '$..y'),
    ]):
        key = f'arrappend-failure:{i}{{s}}'
        env.expect('JSON.SET', key, '$', doc).ok()
        env.expect('JSON.ARRAPPEND', key, path, deep).raiseError().contains('recursion limit exceeded')
        env.expect('JSON.GET', key).equal(doc)
        expected[key] = doc
    # A successful write after failures must still be propagated and replayed.
    key = 'arrappend-success{s}'
    env.expect('JSON.SET', key, '$', '{"a":{"y":[1]},"b":{}}').ok()
    env.expect('JSON.ARRAPPEND', key, '$.*.y', '{"n":[2]}').equal([2, 1])
    expected[key] = '{"a":{"y":[1,{"n":[2]}]},"b":{"y":[{"n":[2]}]}}'
    if env.useSlaves:
        env.expect('WAIT', 1, 10000).equal(1)
        replica = env.getSlaveConnection()
        for key, doc in expected.items():
            env.assertEqual(replica.execute_command('JSON.GET', key), doc)
    if env.useAof:
        env.cmd('DEBUG', 'LOADAOF')
        for key, doc in expected.items():
            env.expect('JSON.GET', key).equal(doc)


#: Documents for the one-walk comparison below: every target present (with an
#: i64::MAX to overflow), some targets missing, and every match blocked.
ONE_WALK_DOCS = (
    {"a": {"b": "s", "n": 1, "arr": [1], "big": 9223372036854775807},
     "o": {"x": {"b": "t", "n": 2.5, "arr": [], "big": 1},
           "y": {"b": "u", "n": 3, "arr": ["z"], "big": 9223372036854775807}}},
    {"a": {}, "o": {"x": {"b": "t", "n": 2, "arr": []}, "y": {}}},
    {"a": 3, "o": {"x": 5, "y": [1]}},
)
#: Each path has a `[`, so the reference spelling below can pad it.
ONE_WALK_PATHS = (
    '$["a"].b', '$["a"].n', '$["a"].arr', '$["a"].big',
    '$.o[*].b', '$.o[*].n', '$.o[*].arr', '$.o[*].big', '$.o["x","y"].n',
    '$["a","a"]', '$["a","a"].n', '$["a","a"].new',
    '$["a"].new.deep', '$.o[*].new.deep',
    '.a["b"]', '.a["n"]', '.o[*]["arr"]', '.a["new"].deep',
    # Deeper than the recursion limit once created.
    '$["a"].' + '.'.join('d%d' % i for i in range(130)),
)
#: The seeded commands and their operands, including ones they reject: a
#: non-string suffix, a non-number increment, an overflow, an over-deep array.
ONE_WALK_COMMANDS = (
    ('JSON.STRAPPEND', '"-x"'),
    ('JSON.STRAPPEND', '5'),
    ('JSON.ARRAPPEND', '"z"', '7'),
    ('JSON.ARRAPPEND', '[' * 126 + ']' * 126),
    ('JSON.NUMINCRBY', '1'),
    ('JSON.NUMINCRBY', '"a"'),
    ('JSON.NUMINCRBY', '9223372036854775807'),
    # Only index zero seeds; a nonzero index never creates.
    ('JSON.ARRINSERT', '0', '"z"', '7'),
    ('JSON.ARRINSERT', '0', '[' * 126 + ']' * 126),
    ('JSON.ARRINSERT', '-1', '"z"'),
)


def test_seeded_writes_in_one_walk_match_two_phase():
    """With the config on, a seeded command on a cached same-depth path applies
    its operation in one walk when no match needs anything created, and seeds
    the two-phase way otherwise. Either way its reply, the resulting document and
    its keyspace events must equal those of the first (uncached, two-phase)
    evaluation. The reference pads the path after its first `[`, with a fresh
    number of spaces each time, so it is neither cached nor a static path.
    """
    env = _env(True)
    env.skipOnCluster()
    con = env.getConnection()
    con.execute_command('CONFIG', 'SET', 'notify-keyspace-events', 'KEA')
    try:
        with con.pubsub() as pubsub:
            pubsub.psubscribe('__keyevent@0__:*')
            env.assertEqual(pubsub.get_message(timeout=1)['type'], 'psubscribe')

            def events():
                # The marker's event comes after every event of the command before it.
                con.execute_command('SET', 'mark{s}', '1')
                received = []
                while (msg := pubsub.get_message(timeout=5))['data'] != 'mark{s}':
                    received.append(msg['channel'].split(':', 1)[1])
                return received

            def run(key, doc, cmd, path):
                con.execute_command('JSON.SET', key, '$', json.dumps(doc))
                events()
                try:
                    reply = con.execute_command(cmd[0], key, path, *cmd[1:])
                except Exception as e:
                    reply = 'error: ' + str(e)
                return reply, con.execute_command('JSON.GET', key, '$'), events()

            pad = 0
            for doc in ONE_WALK_DOCS:
                for path in ONE_WALK_PATHS:
                    for cmd in ONE_WALK_COMMANDS:
                        pad += 1
                        spelled = path.replace('[', '[' + ' ' * pad, 1)
                        expected = run('first{s}', doc, cmd, spelled)
                        for _ in range(3):
                            run('warm{s}', doc, cmd, path)
                        got = run('cached{s}', doc, cmd, path)
                        env.assertEqual(got, expected,
                                        message=f'{cmd[0]} {path} {cmd[1:]} on {doc}')
    finally:
        con.execute_command('CONFIG', 'SET', 'notify-keyspace-events', '')
        con.execute_command('DEL', 'mark{s}', 'first{s}', 'warm{s}', 'cached{s}')


def test_seeded_writes_with_nothing_to_create():
    """Pinned replies, with the config on, for seeded writes on cached paths whose
    targets all exist (the one-walk case): the replies of the config off."""
    env = _env(True)
    doc = json.dumps({"a": {"n": 1, "s": "x", "l": []}, "b": {"n": 2, "s": "y", "l": [0]}})
    for path, cmd, reply, after in (
        ('$[*].n', ('JSON.NUMINCRBY', '1'), '[2,3]', '[2,3]'),
        ('$["a","a"].n', ('JSON.NUMINCRBY', '1'), '[2,3]', '[3]'),
        ('$[*].s', ('JSON.STRAPPEND', '"z"'), [2, 2], '["xz","yz"]'),
        ('$[*].l', ('JSON.ARRAPPEND', '1'), [1, 2], '[[1],[0,1]]'),
        ('$[*].l', ('JSON.ARRINSERT', '0', '1'), [1, 2], '[[1],[1,0]]'),
        ('.a["s"]', ('JSON.STRAPPEND', '"z"'), 2, '["xz"]'),
        ('$[*].s', ('JSON.STRAPPEND', '5'), ERR(''), '["x","y"]'),
        ('$[*].n', ('JSON.NUMINCRBY', '"a"'), ERR(''), '[1,2]'),
    ):
        label = f'{cmd} {path}'
        for _ in range(4):  # the last evaluation is of the cached path
            env.cmd('DEL', KEY)
            env.expect('JSON.SET', KEY, '$', doc).ok()
            attempt = env.expect(cmd[0], KEY, path, *cmd[1:])
        if isinstance(reply, Err):
            attempt.raiseError().contains(reply.fragment)
        else:
            attempt.equal(reply)
        target = (path if path.startswith('$') else '$' + path).replace('["a","a"]', '["a"]')
        env.assertEqual(env.cmd('JSON.GET', KEY, target), after, message=label)
