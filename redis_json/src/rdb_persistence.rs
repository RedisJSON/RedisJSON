/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! RDB v5 save support shared by JSON value managers.
//!
//! [`save_with`] lets a manager serialize its own values while this module owns
//! dictionary lifetime, budgets and record framing. Initialization is performed
//! by `redis_json_module_create!`.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ijson::{CborDecodeError, IValue, StreamEncoderStats, StreamStrings, StringDictionary};
#[doc(hidden)]
pub use ijson::{ContentDictionary, DocUse, StreamDecoder, StreamEncoder, StreamEncoderConfig};
use redis_module::logging::{log_io_error, RedisLogLevel};
use redis_module::{raw, Context, Status};

use crate::backward;

// Two ways to write a string that repeats.
// A stream: a string that several values share is written to an RDB once, where it is first used,
// and as a small id afterwards; the ids are implicit, in the order of the first uses. The writer
// keeps its table in a session that lives between persistence START and ENDED/FAILED events, and
// the reader rebuilds the same table in a session of its own. Records of a stream depend on the
// ones before them.
// A self-contained value (every save without a session: Flex, DUMP, MIGRATE, the ASM snapshot,
// an IO thread): a fresh encoder writes a string that repeats inside the one value once, with ids
// that start at 0 and end with the record. Nothing is shared between values, so a fresh decoder
// reads it with no session and no key.

// A version 5 value record starts with a marker.
// 0: plain CBOR.
// 1: a base id (u32 LE),
// then CBOR that defines and references the strings of one RDB stream (ijson's StreamEncoder).
const MARKER_INLINE: u8 = 0;
const MARKER_STREAM: u8 = 1;
// Marker 2 clears the reader dictionary before new definitions; base IDs stay cumulative.
const MARKER_RESET: u8 = 2;
// Marker 3: self-contained CBOR that defines and references strings; its ids belong to this
// record alone, so it has no base id and needs no session.
const MARKER_LOCAL: u8 = 3;
// The encoder appends after these bytes: the marker 1 header, or four unused bytes and marker 0.
// Marker 2 uses the same header as marker 1.
const STREAM_HEADER_LEN: usize = 5;

// Ceiling on the table the writer builds in the saving process, as a share of the memory Redis
// uses when the save starts, so the table grows with the dataset; 0 turns the writer off.
// When it is reached the strings defined so far keep being referenced and new ones go inline.
// After a budget miss, the next definition-capable document reuses the cleared table.
pub const DEFAULT_RDB_DICTIONARY_MAX_MEMORY_PERCENT: i64 = 20;
pub static RDB_DICTIONARY_MAX_MEMORY_PERCENT: AtomicI64 =
    AtomicI64::new(DEFAULT_RDB_DICTIONARY_MAX_MEMORY_PERCENT);
// Whether the server runs Flex; set once by init(). Flex never writes or reads a stream.
static BIGREDIS_ENABLED: AtomicBool = AtomicBool::new(false);
// Slot migrations this node is exporting. A fork child started meanwhile may write the migration
// snapshot, which the destination loads without a session, so such a save never streams.
static ASM_EXPORTS: AtomicUsize = AtomicUsize::new(0);
// Whether a save on a core that passes no persistence info never streams; set by
// require_persistence_flags(). Such a core cannot say that a save feeds a syncer or a backup.
static PERSISTENCE_FLAGS_REQUIRED: AtomicBool = AtomicBool::new(false);

/// Creates a fresh dictionary for each save. Without a custom factory, saves use
/// [`ijson::AddressDictionary`]; custom factories may supply any [`StringDictionary`].
/// Factories must return empty dictionaries whose entry allocations fit the configured budget.
pub type DictionaryFactory = fn() -> Box<dyn StringDictionary>;

/// Selects a custom dictionary after the consumer has initialized its backend.
/// Call only from the module's `init` callback, on the Redis main thread.
/// Omitting this call keeps [`ijson::AddressDictionary`]. Each save creates a fresh
/// dictionary from this factory and uses it for the entire stream.
pub fn set_dictionary_factory(factory: DictionaryFactory) {
    DICTIONARY_FACTORY.set(Some(factory));
}

/// Writes every value self-contained on a core that passes no persistence info, as a core that
/// predates `REDISMODULE_PERSISTENCE_FLAG_SYNCER` and `REDISMODULE_PERSISTENCE_FLAG_STDRDB` does.
/// For a build that runs on Redis Enterprise, where such a save may feed a syncer or a backup
/// that is restored one key at a time. Without this call, as on OSS, such a save streams.
/// Call only from the module's `init` callback, on the Redis main thread.
pub fn require_persistence_flags() {
    PERSISTENCE_FLAGS_REQUIRED.store(true, Ordering::Relaxed);
}

thread_local! {
    // Initialization and persistence callbacks run on the main thread, including its fork child.
    static DICTIONARY_FACTORY: Cell<Option<DictionaryFactory>> = const { Cell::new(None) };
    // Redis invokes a stream's lifecycle and value callbacks on the same thread.
    // The load session owns string handles; cleanup never resets the live intern cache.
    // Persistence events bracket synchronous key callbacks. Flex IO threads have no session.
    // A save session lives from persistence START to the end of the save. A load session lives
    // from loading START to the end of the load, or until a stream record fails.
    static SAVE_SESSION: RefCell<Option<SaveSession>> = const { RefCell::new(None) };
    static LOAD_SESSION: RefCell<Option<LoadSession>> = const { RefCell::new(None) };
    /// Stream records refused outside a load, which RESTORE and per-key importers cause.
    static NO_STREAM_REFUSALS: Cell<u64> = const { Cell::new(0) };
    /// When the last of them was refused.
    static NO_STREAM_LAST_REFUSAL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// A refusal this long after the previous one starts a new incident, whose count starts at 1.
const NO_STREAM_INCIDENT_GAP: Duration = Duration::from_secs(60);

#[cfg(test)]
thread_local! {
    /// Messages logged through an IO handle, which tests check.
    static IO_LOGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// What the server reports as used memory; a unit test has no server to ask.
    static USED_MEMORY_FOR_TESTS: Cell<Option<u64>> = const { Cell::new(None) };
    /// Whether the server is loading a file or a replica stream.
    static SERVER_LOADING_FOR_TESTS: Cell<bool> = const { Cell::new(false) };
}

/// The writer of one RDB stream. Dropping it forgets which strings were defined, so every later
/// record of the stream is self-contained.
struct SaveSession {
    encoder: Box<dyn SaveEncoder>,
    reset_pending: bool,
    // Times the table filled up and was cleared; a save that logs any ran into the ceiling.
    resets: u64,
    stream_docs: u64,
    inline_docs: u64,
}

type EncodeCallback<'a> = dyn FnMut(&RdbStringEncoder<'_>, &mut Vec<u8>) -> Result<(), ()> + 'a;

// Dispatch once per document so the default IValue writer keeps static string lookups.
trait SaveEncoder {
    fn stats(&self) -> StreamEncoderStats;
    fn is_poisoned(&self) -> bool;
    fn reset_if_needed(&mut self) -> bool;
    fn encode_into(&mut self, out: &mut Vec<u8>, value: &IValue) -> DocUse;
    fn encode_with(
        &mut self,
        out: &mut Vec<u8>,
        encode: &mut EncodeCallback<'_>,
    ) -> Result<DocUse, ()>;
    #[cfg(test)]
    fn poison(&mut self);
}

impl<D: StringDictionary> SaveEncoder for StreamEncoder<D> {
    fn stats(&self) -> StreamEncoderStats {
        self.stats()
    }
    fn is_poisoned(&self) -> bool {
        self.is_poisoned()
    }
    fn reset_if_needed(&mut self) -> bool {
        self.reset_if_needed()
    }
    fn encode_into(&mut self, out: &mut Vec<u8>, value: &IValue) -> DocUse {
        self.encode_into(out, value)
    }
    fn encode_with(
        &mut self,
        out: &mut Vec<u8>,
        encode: &mut EncodeCallback<'_>,
    ) -> Result<DocUse, ()> {
        self.encode_with(out, encode)
    }
    #[cfg(test)]
    fn poison(&mut self) {
        self.poison();
    }
}

fn make_encoder(config: StreamEncoderConfig) -> Box<dyn SaveEncoder> {
    match DICTIONARY_FACTORY.get() {
        None => Box::new(StreamEncoder::new(config)),
        Some(factory) => Box::new(StreamEncoder::with_dictionary(config, factory())),
    }
}

impl SaveSession {
    fn new(config: StreamEncoderConfig) -> Self {
        Self {
            encoder: make_encoder(config),
            reset_pending: false,
            resets: 0,
            stream_docs: 0,
            inline_docs: 0,
        }
    }

    /// Encodes a value of this stream as `bytes[start..]`. The encoder appends after the header
    /// bytes, so a document that uses no string of the stream skips the first four of them and
    /// keeps the marker 0 that fills the last.
    fn encode(&mut self, value: &IValue) -> (Vec<u8>, usize) {
        let (base_id, mut bytes) = self.begin_record();
        let used = self.encoder.encode_into(&mut bytes, value);
        self.finish_record(bytes, base_id, used)
    }

    fn encode_with<E>(
        &mut self,
        encode: impl FnOnce(&RdbStringEncoder<'_>, &mut Vec<u8>) -> Result<(), E>,
    ) -> Result<(Vec<u8>, usize), E> {
        let (base_id, mut bytes) = self.begin_record();
        let mut encode = Some(encode);
        let mut error = None;
        let used = self.encoder.encode_with(&mut bytes, &mut |strings, out| {
            encode.take().expect("one callback per document")(strings, out)
                .map_err(|e| error = Some(e))
        });
        match used {
            Ok(used) => Ok(self.finish_record(bytes, base_id, used)),
            Err(()) => Err(error.expect("callback error recorded above")),
        }
    }

    fn begin_record(&mut self) -> (u32, Vec<u8>) {
        let base_id = self.encoder.stats().defs as u32;
        if self.encoder.reset_if_needed() {
            self.reset_pending = true;
            self.resets += 1;
        }
        (base_id, vec![MARKER_INLINE; STREAM_HEADER_LEN])
    }

    fn finish_record(
        &mut self,
        mut bytes: Vec<u8>,
        base_id: u32,
        used: DocUse,
    ) -> (Vec<u8>, usize) {
        if used == DocUse::default() {
            self.inline_docs += 1;
            return (bytes, STREAM_HEADER_LEN - 1);
        }
        bytes[0] = if std::mem::take(&mut self.reset_pending) {
            MARKER_RESET
        } else {
            MARKER_STREAM
        };
        bytes[1..STREAM_HEADER_LEN].copy_from_slice(&base_id.to_le_bytes());
        self.stream_docs += 1;
        (bytes, 0)
    }

    fn summary(&self, phase: &str) -> String {
        let stats = self.encoder.stats();
        format!(
            "JSON RDB dictionary phase={phase} defs={} def_bytes={} refs={} resets={} stream_docs={} inline_docs={} poisoned={}",
            stats.defs, stats.def_bytes, stats.refs, self.resets, self.stream_docs, self.inline_docs,
            self.encoder.is_poisoned(),
        )
    }
}

/// The reader of one RDB stream: the strings its records defined so far, in the order they came.
struct LoadSession {
    decoder: StreamDecoder,
    stream_docs: u64,
}

impl LoadSession {
    fn new() -> Self {
        Self {
            decoder: StreamDecoder::new(),
            stream_docs: 0,
        }
    }

    fn summary(&self, phase: &str) -> String {
        let stats = self.decoder.stats();
        format!(
            "JSON RDB dictionary phase={phase} defs={} def_bytes={} refs={} stream_docs={}",
            stats.defs, stats.def_bytes, stats.refs, self.stream_docs,
        )
    }
}

/// Whether this thread's load session holds strings, for active defrag, which must not reset the
/// string cache under a decoder that holds strings interned in it.
pub(crate) fn load_session_is_live() -> bool {
    LOAD_SESSION.with_borrow(|session| {
        session
            .as_ref()
            .is_some_and(|session| !session.decoder.is_empty())
    })
}

// A module argument skips the range check of CONFIG SET, so a value outside 0 to 100 counts as
// the nearest bound: a negative percentage switches the writer off.
fn memory_percent() -> usize {
    RDB_DICTIONARY_MAX_MEMORY_PERCENT
        .load(Ordering::Relaxed)
        .clamp(0, 100) as usize
}

/// The table budget of one save: `percent` of `used_memory`. A server that does not report its
/// memory gets no table.
fn save_budget(percent: usize, used_memory: Option<u64>) -> usize {
    used_memory.map_or(0, |used| {
        usize::try_from(u128::from(used) * percent as u128 / 100).unwrap_or(usize::MAX)
    })
}

fn used_memory(ctx: *mut raw::RedisModuleCtx) -> Option<u64> {
    #[cfg(test)]
    {
        let _ = ctx;
        USED_MEMORY_FOR_TESTS.get()
    }
    #[cfg(not(test))]
    {
        let used = Context::new(ctx)
            .server_info("memory")
            .field("used_memory")?;
        used.try_as_str().ok()?.parse().ok()
    }
}

// The module API that logs does not exist under cargo test, where the message is only checked:
// the log helper may pass it to the server as a printf format. The callbacks cannot unwind, so a
// percent character aborts the test run after printing the message.
fn log_io(rdb: *mut raw::RedisModuleIO, level: RedisLogLevel, message: &str) {
    if cfg!(test) {
        assert!(!message.contains('%'), "{message}");
        #[cfg(test)]
        IO_LOGS.with_borrow_mut(|logs| logs.push(format!("{} {message}", level.as_ref())));
    } else {
        log_io_error(rdb, level, message);
    }
}

// Server events have no IO handle to log through.
fn log_event(ctx: *mut raw::RedisModuleCtx, message: &str) {
    if cfg!(test) {
        assert!(!message.contains('%'), "{message}");
    } else {
        Context::new(ctx).log_notice(message);
    }
}

pub(crate) fn init(ctx: &Context) -> Status {
    // bigredis-enabled is immutable; missing config on OSS means RAM-only Redis.
    let flex = crate::read_yes_no_config(ctx, "bigredis-enabled");
    BIGREDIS_ENABLED.store(flex, Ordering::Relaxed);
    for (id, callback) in [
        (
            raw::REDISMODULE_EVENT_PERSISTENCE,
            persistence_event as unsafe extern "C" fn(_, _, _, _),
        ),
        (
            raw::REDISMODULE_EVENT_LOADING,
            loading_event as unsafe extern "C" fn(_, _, _, _),
        ),
        (
            raw::REDISMODULE_EVENT_FLUSHDB,
            crate::schema::flush_event::<ijson::IValue> as unsafe extern "C" fn(_, _, _, _),
        ),
        (
            raw::REDISMODULE_EVENT_SWAPDB,
            crate::schema::swapdb_event::<ijson::IValue> as unsafe extern "C" fn(_, _, _, _),
        ),
    ] {
        let event = raw::RedisModuleEvent { id, dataver: 1 };
        if raw::subscribe_to_server_event(ctx.ctx, event, Some(callback)) != Status::Ok {
            return Status::Err;
        }
    }
    // A server without atomic slot migration has no such event and no snapshot to protect.
    let migration = raw::RedisModuleEvent {
        id: raw::REDISMODULE_EVENT_CLUSTER_SLOT_MIGRATION,
        dataver: 1,
    };
    let _ = raw::subscribe_to_server_event(ctx.ctx, migration, Some(slot_migration_event));
    // A command can be invoked by another module during SAVE, or after an aborted
    // module-initiated RdbSave that did not publish a persistence-ended event.
    // Stop sharing before such a command can produce a standalone DUMP/MIGRATE.
    // SAFETY: Redis owns ctx and retains this callback; flags 0 include module calls.
    let filter = unsafe {
        raw::RedisModule_RegisterCommandFilter.unwrap()(ctx.ctx, Some(command_filter), 0)
    };
    if filter.is_null() {
        Status::Err
    } else {
        Status::Ok
    }
}

fn has_key(rdb: *mut raw::RedisModuleIO) -> bool {
    // SAFETY: rdb is supplied by Redis. The borrowed key is only checked for null.
    unsafe { !raw::RedisModule_GetKeyNameFromIO.unwrap()(rdb).is_null() }
}

/// Settings of the encoder of one self-contained value. With the writer off it defines nothing,
/// so the record is plain.
fn local_config() -> StreamEncoderConfig {
    StreamEncoderConfig {
        table_budget_bytes: if memory_percent() == 0 { 0 } else { usize::MAX },
    }
}

/// Whether the value that a fresh encoder wrote is smaller than its plain form.
fn pays(stats: StreamEncoderStats) -> bool {
    stats.saved_bytes > stats.defs
}

/// A value outside any stream. A fresh encoder defines the strings that repeat inside the value.
/// The record keeps that form (marker 3) only when it is smaller than the plain one. Strings that
/// other values share but this one holds once are defined and never referenced, which is what the
/// size check pays for.
fn encode_value(value: &IValue) -> Vec<u8> {
    let mut bytes = vec![MARKER_LOCAL];
    let mut encoder = StreamEncoder::new(local_config());
    let used = encoder.encode_into(&mut bytes, value);
    if used == DocUse::default() {
        // Nothing was defined: the bytes are the plain ones.
        bytes[0] = MARKER_INLINE;
    } else if !pays(encoder.stats()) {
        bytes.clear();
        bytes.push(MARKER_INLINE);
        ijson::encode_into(value, &mut bytes);
    }
    bytes
}

/// Encodes a value as `bytes[start..]`. A keyed value is encoded by the session of the save, when
/// it has one. Saves without a session (Flex, the writer is off), keyless values, and poisoned
/// encoders stay self-contained.
fn encode_for_save(value: &IValue, keyed: bool) -> (Vec<u8>, usize) {
    keyed
        .then(|| SAVE_SESSION.with_borrow_mut(|session| session.as_mut().map(|s| s.encode(value))))
        .flatten()
        .unwrap_or_else(|| (encode_value(value), 0))
}

pub(crate) fn save_value(rdb: *mut raw::RedisModuleIO, value: &IValue) {
    // SaveDataTypeToString/Serialize have no key and always remain self-contained.
    // DUMP, MIGRATE and the ASM slot snapshot do carry a key: the command filter ends the session
    // before any command runs, and the ASM child has none.
    let (bytes, start) = encode_for_save(value, has_key(rdb));
    // A failed write fails the whole save, so a record that was encoded but not written is never
    // followed by one that refers to the strings it defined.
    raw::save_slice(rdb, &bytes[start..]);
}

/// String wrappers for an external manager's CBOR serializer.
pub type RdbStringEncoder<'a> = StreamStrings<'a>;

/// Saves one external manager value using the current RDB v5 stream.
///
/// `rdb` must be the IO handle from this value's save callback. The callback writes
/// one complete CBOR document in wire order, wrapping object keys and string
/// values with [`RdbStringEncoder::string`]. It must not run Redis commands or
/// recursively call a save helper. Plain non-string values use normal Serde encoding.
///
/// The optional call to [`set_dictionary_factory`] from the module's `init` callback selects
/// the dictionary once at initialization; omitting it uses [`ijson::AddressDictionary`].
/// Every manager in a save shares that dictionary.
///
/// Dictionaries obey the budget from `json-rdb-dictionary-max-memory-percent` through their
/// `insert` method.
/// With [`ijson::ContentDictionary`], source strings need only live through this
/// callback. Borrowing implementations must keep defined storage alive and
/// unchanged for the stream.
/// Unkeyed saves and saves outside a persistence session are self-contained: a string that
/// repeats inside the value is written once. The callback runs a second time when the strings it
/// defined do not pay for themselves and the plain form is written instead, so it must serialize
/// the same value each time.
///
/// Serialization errors write no record and disable subsequent references. The
/// manager must propagate the error through its save callback so Redis aborts the save.
///
/// ```no_run
/// # fn save(rdb: *mut redis_module::raw::RedisModuleIO, text: &str) {
/// rejson::rdb_persistence::save_with(rdb, |strings, out| {
///     ciborium::into_writer(&strings.string(text), out)
/// }).unwrap();
/// # }
/// ```
pub fn save_with<E>(
    rdb: *mut raw::RedisModuleIO,
    encode: impl FnMut(&RdbStringEncoder<'_>, &mut Vec<u8>) -> Result<(), E>,
) -> Result<(), E> {
    let keyed = has_key(rdb);
    let (bytes, start) = SAVE_SESSION.with_borrow_mut(|slot| {
        if let Some(session) = slot.as_mut().filter(|_| keyed) {
            session.encode_with(encode)
        } else {
            encode_self_contained(encode).map(|bytes| (bytes, 0))
        }
    })?;
    raw::save_slice(rdb, &bytes[start..]);
    Ok(())
}

/// Saves one external manager value as a self-contained record, even during a save that
/// streams. Use it for a format that is only ever read one key at a time, such as a standard RDB
/// export that is imported through RESTORE. The callback follows the rules of [`save_with`],
/// and the stream's table of shared strings is neither read nor changed.
pub fn save_self_contained<E>(
    rdb: *mut raw::RedisModuleIO,
    encode: impl FnMut(&RdbStringEncoder<'_>, &mut Vec<u8>) -> Result<(), E>,
) -> Result<(), E> {
    let bytes = encode_self_contained(encode)?;
    raw::save_slice(rdb, &bytes);
    Ok(())
}

/// Marker 3 when the strings that repeat inside the value pay for their definitions, else plain.
fn encode_self_contained<E>(
    mut encode: impl FnMut(&RdbStringEncoder<'_>, &mut Vec<u8>) -> Result<(), E>,
) -> Result<Vec<u8>, E> {
    let mut bytes = vec![MARKER_LOCAL];
    let mut encoder = StreamEncoder::with_dictionary(local_config(), ContentDictionary::default());
    let used = encoder.encode_with(&mut bytes, &mut encode)?;
    if used == DocUse::default() {
        bytes[0] = MARKER_INLINE;
    } else if !pays(encoder.stats()) {
        bytes.clear();
        bytes.push(MARKER_INLINE);
        StreamEncoder::new(StreamEncoderConfig {
            table_budget_bytes: 0,
        })
        .encode_with(&mut bytes, &mut encode)?;
    }
    Ok(bytes)
}

/// Why a value record was refused. Redis only learns that the load failed, so this is logged.
/// Refusing a record while a file loads stops the server, and its exit status can be 0: the RDB
/// checker it runs on the file skips module values. The log line is the only sign of the cause.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LoadError {
    /// Redis could not read the record. It reports the read error itself.
    ShortRead,
    /// A marker that is reserved or unknown.
    Marker(u8),
    /// A stream record outside a keyed load that armed a session.
    NoStream,
    /// The record does not start where the table of defined strings ends, so an earlier record
    /// that defines strings was skipped, repeated or reordered.
    BaseId {
        expected: usize,
        found: u32,
    },
    Cbor(CborDecodeError),
}

impl From<CborDecodeError> for LoadError {
    fn from(error: CborDecodeError) -> Self {
        Self::Cbor(error)
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShortRead => f.write_str("short_read"),
            Self::Marker(marker) => write!(f, "marker_{marker}"),
            Self::NoStream => f.write_str("no_stream"),
            Self::BaseId { expected, found } => {
                write!(f, "base_id_mismatch expected={expected} found={found}")
            }
            Self::Cbor(error) => write!(f, "cbor_{error:?}"),
        }
    }
}

/// Whether the server is loading a file or a replica stream, as opposed to running RESTORE.
fn server_is_loading(rdb: *mut raw::RedisModuleIO) -> bool {
    #[cfg(test)]
    {
        let _ = rdb;
        SERVER_LOADING_FOR_TESTS.get()
    }
    #[cfg(not(test))]
    {
        // SAFETY: `rdb` is the IO handle the core passed to this type's load callback, which runs
        // on the main thread; the context it returns lives as long as the handle.
        let ctx = unsafe {
            raw::RedisModule_GetContextFromIO.expect("the module API is initialized")(rdb)
        };
        Context::new(ctx)
            .get_flags()
            .contains(redis_module::ContextFlags::LOADING)
    }
}

/// Loads one value record of this module's type and logs a refusal through `rdb`.
pub(crate) fn load_value(rdb: *mut raw::RedisModuleIO) -> Option<IValue> {
    // A stream record that fails releases the session, so ask before decoding. Flex loads arm no
    // session, so the server's own loading flag counts as well.
    let loading = LOAD_SESSION.with_borrow(Option::is_some) || server_is_loading(rdb);
    match read_value(rdb) {
        Ok(value) => Some(value),
        Err(LoadError::ShortRead) => None,
        Err(error) => {
            let mut message =
                format!("JSON RDB dictionary phase=load status=refused reason={error}");
            let level = if loading {
                RedisLogLevel::Warning
            } else if error == LoadError::NoStream {
                // The RDB went to a consumer that reads it key by key. Every such key fails, so
                // warn at the 1st, 2nd, 4th, ... refusal of an incident to keep the log readable.
                let now = Instant::now();
                let new_incident = NO_STREAM_LAST_REFUSAL
                    .get()
                    .is_none_or(|last| now.duration_since(last) >= NO_STREAM_INCIDENT_GAP);
                let refusals = if new_incident {
                    1
                } else {
                    NO_STREAM_REFUSALS.get() + 1
                };
                NO_STREAM_REFUSALS.set(refusals);
                NO_STREAM_LAST_REFUSAL.set(Some(now));
                message.push_str(&format!(" refusals={refusals}"));
                if refusals.is_power_of_two() {
                    RedisLogLevel::Warning
                } else {
                    RedisLogLevel::Verbose
                }
            } else {
                RedisLogLevel::Verbose
            };
            log_io(rdb, level, &message);
            None
        }
    }
}

/// Loads one value record without logging through `rdb`. Another manager's loader passes an IO
/// that may have no module type, such as CRDT's standard RDB load, and logging through that IO
/// crashes the server. The caller reports the error with its own context.
pub(crate) fn read_value(rdb: *mut raw::RedisModuleIO) -> Result<IValue, LoadError> {
    let bytes = raw::load_string_buffer(rdb).map_err(|_| {
        LOAD_SESSION.set(None);
        LoadError::ShortRead
    })?;
    decode_for_load(bytes.as_ref(), has_key(rdb))
}

fn decode_for_load(bytes: &[u8], keyed: bool) -> Result<IValue, LoadError> {
    let limit_depth = backward::legacy_rdb_depth_limit_enabled();
    match bytes.split_first() {
        Some((&MARKER_INLINE, cbor)) => {
            ijson::decode_with_depth_limit(cbor, limit_depth).map_err(LoadError::from)
        }
        Some((&MARKER_LOCAL, cbor)) => StreamDecoder::new()
            .decode(cbor, limit_depth)
            .map_err(LoadError::from),
        Some((&marker @ (MARKER_STREAM | MARKER_RESET), record)) => {
            decode_stream_record(record, keyed, limit_depth, marker == MARKER_RESET)
        }
        Some((&marker, _)) => Err(LoadError::Marker(marker)),
        None => Err(CborDecodeError::DecodeError.into()),
    }
}

fn decode_stream_record(
    record: &[u8],
    keyed: bool,
    limit_depth: bool,
    reset_dictionary: bool,
) -> Result<IValue, LoadError> {
    LOAD_SESSION.with_borrow_mut(|slot| {
        // Only a loading START event can arm a stream, so RESTORE and reads
        // without a key can never resolve one.
        let session = slot.as_mut().filter(|_| keyed).ok_or(LoadError::NoStream)?;
        let result =
            decode_stream_document(&mut session.decoder, record, limit_depth, reset_dictionary);
        match &result {
            Ok(_) => session.stream_docs += 1,
            // The decoder refuses every record after a failure, so its table is released now.
            Err(_) => *slot = None,
        }
        result
    })
}

fn decode_stream_document(
    decoder: &mut StreamDecoder,
    record: &[u8],
    limit_depth: bool,
    reset_dictionary: bool,
) -> Result<IValue, LoadError> {
    let (base_id, document) = record
        .split_first_chunk()
        .ok_or(CborDecodeError::DecodeError)?;
    let found = u32::from_le_bytes(*base_id);
    let expected = decoder.stats().defs as usize;
    if found as usize != expected {
        return Err(LoadError::BaseId { expected, found });
    }
    if reset_dictionary {
        decoder.reset();
    }
    let value = decoder.decode(document, limit_depth)?;
    // A reset must advance the cumulative position so dropping its record is detectable.
    if reset_dictionary && decoder.stats().defs as usize == expected {
        return Err(CborDecodeError::InvalidValue.into());
    }
    Ok(value)
}

unsafe extern "C" fn command_filter(_ctx: *mut raw::RedisModuleCommandFilterCtx) {
    SAVE_SESSION.set(None);
}

/// Whether this save may share strings across keys. A stream makes each record depend on the ones
/// before it, so it is only for a save that Redis reads back through its loading events in order.
/// Flex never writes one: it can keep any value on flash undecoded and decode it later alone.
/// Neither does a save while this node exports slots: the destination loads that snapshot without
/// a session. Neither does a save for a syncer, which an Enterprise replica-of uses: it converts
/// the RDB into one RESTORE per key and cannot read a stream record. Nor a standard RDB (a backup
/// or an export), which import also restores one key at a time. The core says so in the flags of
/// the persistence event. A build that requires the flags never streams on a core without them.
fn cross_key_stream_allowed(
    flex: bool,
    budget: usize,
    asm_export: bool,
    syncer: bool,
    stdrdb: bool,
    unflagged: bool,
) -> bool {
    !flex && budget > 0 && !asm_export && !syncer && !stdrdb && !unflagged
}

/// The flags the core set on this save, `REDISMODULE_PERSISTENCE_FLAG_*`. A core that predates
/// them passes no data, which reads as none.
///
/// # Safety
/// `data` is null or points to the `RedisModulePersistenceInfo` the core passed to the callback.
unsafe fn persistence_flags(data: *mut c_void) -> u64 {
    // SAFETY: the caller guarantees `data` is null or valid for reads.
    let info = unsafe { data.cast::<raw::RedisModulePersistenceInfo>().as_ref() };
    info.map_or(0, |info| info.flags)
}

unsafe extern "C" fn slot_migration_event(
    _ctx: *mut raw::RedisModuleCtx,
    _event: raw::RedisModuleEvent,
    subevent: u64,
    _data: *mut c_void,
) {
    match subevent {
        raw::REDISMODULE_SUBEVENT_CLUSTER_SLOT_MIGRATION_MIGRATE_STARTED => {
            ASM_EXPORTS.fetch_add(1, Ordering::Relaxed);
        }
        raw::REDISMODULE_SUBEVENT_CLUSTER_SLOT_MIGRATION_MIGRATE_COMPLETED
        | raw::REDISMODULE_SUBEVENT_CLUSTER_SLOT_MIGRATION_MIGRATE_FAILED => {
            // A module loaded while a task runs sees its end without its start.
            let _ = ASM_EXPORTS
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        }
        _ => {}
    }
}

unsafe extern "C" fn persistence_event(
    ctx: *mut raw::RedisModuleCtx,
    _event: raw::RedisModuleEvent,
    subevent: u64,
    data: *mut c_void,
) {
    // Whatever starts or ends a save, the session of an earlier one must not outlive it.
    let phase = match subevent {
        raw::REDISMODULE_SUBEVENT_PERSISTENCE_RDB_START
        | raw::REDISMODULE_SUBEVENT_PERSISTENCE_AOF_START
        | raw::REDISMODULE_SUBEVENT_PERSISTENCE_SYNC_RDB_START
        | raw::REDISMODULE_SUBEVENT_PERSISTENCE_SYNC_AOF_START => {
            let percent = memory_percent();
            let budget = save_budget(percent, used_memory(ctx));
            let flex = BIGREDIS_ENABLED.load(Ordering::Relaxed);
            let asm_export = ASM_EXPORTS.load(Ordering::Relaxed) > 0;
            // Without a session every value is self-contained.
            // SAFETY: the core passes null or a `RedisModulePersistenceInfo` for these subevents.
            let flags = unsafe { persistence_flags(data) };
            let syncer = flags & u64::from(raw::REDISMODULE_PERSISTENCE_FLAG_SYNCER) != 0;
            let stdrdb = flags & u64::from(raw::REDISMODULE_PERSISTENCE_FLAG_STDRDB) != 0;
            let unflagged = data.is_null() && PERSISTENCE_FLAGS_REQUIRED.load(Ordering::Relaxed);
            SAVE_SESSION.set(
                cross_key_stream_allowed(flex, budget, asm_export, syncer, stdrdb, unflagged).then(
                    || {
                        SaveSession::new(StreamEncoderConfig {
                            table_budget_bytes: budget,
                        })
                    },
                ),
            );
            let mode = match (percent, budget, flex, asm_export, syncer, stdrdb, unflagged) {
                (0, ..) => "plain reason=off",
                (_, 0, ..) => "local reason=budget",
                (_, _, true, ..) => "local reason=flex",
                (_, _, _, true, ..) => "local reason=asm",
                (_, _, _, _, true, ..) => "local reason=syncer",
                (_, _, _, _, _, true, _) => "local reason=stdrdb",
                (.., true) => "local reason=no_flags",
                _ => "stream",
            };
            log_event(
                ctx,
                &format!(
                    "JSON RDB dictionary phase=persistence_start mode={mode} percent={percent} budget_bytes={budget}"
                ),
            );
            return;
        }
        raw::REDISMODULE_SUBEVENT_PERSISTENCE_ENDED => "persistence_ended",
        raw::REDISMODULE_SUBEVENT_PERSISTENCE_FAILED => "persistence_failed",
        _ => return,
    };
    if let Some(session) = SAVE_SESSION.take() {
        // A server that saved no JSON value has nothing to report.
        if session.stream_docs + session.inline_docs > 0 {
            log_event(ctx, &session.summary(phase));
        }
    }
}

unsafe extern "C" fn loading_event(
    ctx: *mut raw::RedisModuleCtx,
    _event: raw::RedisModuleEvent,
    subevent: u64,
    _data: *mut c_void,
) {
    match subevent {
        raw::REDISMODULE_SUBEVENT_LOADING_RDB_START
        | raw::REDISMODULE_SUBEVENT_LOADING_AOF_START
        | raw::REDISMODULE_SUBEVENT_LOADING_REPL_START => {
            // Flex never writes a stream and can keep a record undecoded, so it never reads one.
            let session = (!BIGREDIS_ENABLED.load(Ordering::Relaxed)).then(LoadSession::new);
            LOAD_SESSION.set(session);
        }
        raw::REDISMODULE_SUBEVENT_LOADING_ENDED | raw::REDISMODULE_SUBEVENT_LOADING_FAILED => {
            if let Some(session) = LOAD_SESSION.take() {
                // A load without stream records has nothing to report.
                if session.stream_docs > 0 {
                    let phase = if subevent == raw::REDISMODULE_SUBEVENT_LOADING_ENDED {
                        "loading_ended"
                    } else {
                        "loading_failed"
                    };
                    log_event(ctx, &session.summary(phase));
                }
            }
        }
        // Flex adds intermediate SST/RDB events; they do not end the full load.
        _ => {}
    }
}

#[cfg(test)]
mod module_api_tests;
#[cfg(test)]
mod tests;
