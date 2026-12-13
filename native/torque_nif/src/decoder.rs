use crate::atoms;
use crate::native_decode::{
    self, builder_error_term, release, with_term_builder, BinaryKeys, Floats, ObjectKeys, Strings,
    TermBuilder,
};
use crate::nif_util::{make_list, make_tuple2, timeslice_percent, REDUCTION_COUNT};
use crate::types::{value_to_term, MAX_DEPTH};
use crate::{CompiledPaths, ParsedDocument, PathSeg};
use rustler::sys::{enif_make_sub_binary, ERL_NIF_TERM};
use rustler::{
    schedule, Atom, Binary, Encoder, Env, ListIterator, NewBinary, NifResult, ResourceArc, Term,
};
use sonic_rs::extract::{Extracted, Keys, Repeat, Results, Seg, Validate};
use sonic_rs::{JsonContainerTrait, JsonValueTrait};
use std::borrow::Cow;
use std::cell::RefCell;

const GET_MANY_STACK: usize = 64;

/// Below this many built terms the enif_consume_timeslice call costs more than
/// the accounting is worth — mirrors the encoder's TIMESLICE_MIN_BYTES guard,
/// so scalar extractions pay only this one branch.
const TIMESLICE_MIN_NODES: usize = 512;
/// Terms built per BEAM reduction. Calibrated for parity with the byte-based
/// accounting used by parse/decode/encode (20 bytes per reduction): typical
/// JSON runs ~5-10 source bytes per built term, so extracting a subtree
/// charges roughly what decoding the same content would. Long strings count
/// as one term, so string-heavy content charges less; both schemes are coarse
/// work proxies, not wall-clock estimates.
const NODES_PER_REDUCTION: usize = 4;

/// Report term-building work from the get family to the scheduler. The
/// pointer lookup itself is sub-microsecond, but `value_to_term` cost is
/// proportional to the extracted subtree, which only the node counter sees.
#[inline]
fn consume_timeslice_nodes(env: Env, nodes: usize) {
    if nodes >= TIMESLICE_MIN_NODES {
        let reds = nodes / NODES_PER_REDUCTION;
        schedule::consume_timeslice(env, ((reds * 100 / REDUCTION_COUNT) as i32).clamp(1, 100));
    }
}

/// Stack-first accumulator for per-path result terms: fills a fixed array,
/// spilling to a heap Vec only past `GET_MANY_STACK` entries — or immediately,
/// with exact capacity, when a larger size is known up front via `with_hint`.
struct TermAcc {
    stack: [ERL_NIF_TERM; GET_MANY_STACK],
    count: usize,
    heap: Option<Vec<ERL_NIF_TERM>>,
}

impl TermAcc {
    #[inline]
    fn new() -> Self {
        Self::with_hint(0)
    }

    #[inline]
    fn with_hint(n: usize) -> Self {
        TermAcc {
            stack: [0; GET_MANY_STACK],
            count: 0,
            heap: if n > GET_MANY_STACK {
                Some(Vec::with_capacity(n))
            } else {
                None
            },
        }
    }

    #[inline]
    fn push(&mut self, term: ERL_NIF_TERM) {
        if self.count < GET_MANY_STACK && self.heap.is_none() {
            self.stack[self.count] = term;
        } else {
            self.heap
                .get_or_insert_with(|| {
                    let mut v = Vec::with_capacity(GET_MANY_STACK * 2);
                    v.extend_from_slice(&self.stack[..self.count]);
                    v
                })
                .push(term);
        }
        self.count += 1;
    }

    #[inline]
    fn into_list<'a>(self, env: Env<'a>) -> Term<'a> {
        let terms = match &self.heap {
            Some(v) => v.as_slice(),
            None => &self.stack[..self.count],
        };
        make_list(env, terms)
    }
}

/// Parses an RFC 6901 array index. Numeric tokens with leading zeroes remain
/// object keys so raw and compiled pointers resolve them identically.
#[inline]
fn array_index(token: &str) -> Option<usize> {
    let b = token.as_bytes();
    match b {
        [] => None,
        [b'0'] => Some(0),
        [first, ..] if first.is_ascii_digit() && *first != b'0' => token.parse().ok(),
        _ => None,
    }
}

/// Looks up `key` in an object.
///
/// With unique keys, uses sonic-rs's internal index (fast). Otherwise, does a
/// reverse linear scan so that the last value wins, matching the duplicate-key
/// behaviour of `value_to_term` / `build_map_dedup`.
#[inline]
fn object_get<'v>(
    value: &'v sonic_rs::Value,
    key: &str,
    keys: Keys,
) -> Option<&'v sonic_rs::Value> {
    match keys {
        Keys::Unique => value.get(key),
        Keys::Repeatable => value.as_object()?.get_last(&key),
    }
}

/// The `unique_keys` option as the key policy.
#[inline]
fn key_policy(unique_keys: bool) -> Keys {
    if unique_keys {
        Keys::Unique
    } else {
        Keys::Repeatable
    }
}

/// RFC 6901 unescaping of one pointer segment: `~1` is `/` and `~0` is `~`.
/// Returns `None` for any other `~`, which RFC 6901 does not allow.
#[inline]
fn unescape(segment: &str) -> Option<Cow<'_, str>> {
    if !segment.contains('~') {
        return Some(Cow::Borrowed(segment));
    }
    let mut out = String::with_capacity(segment.len());
    let mut rest = segment;
    while let Some(i) = rest.find('~') {
        out.push_str(&rest[..i]);
        out.push(match rest.as_bytes().get(i + 1) {
            Some(b'1') => '/',
            Some(b'0') => '~',
            _ => return None,
        });
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    Some(Cow::Owned(out))
}

#[inline]
fn pointer_lookup<'v>(
    value: &'v sonic_rs::Value,
    path: &str,
    keys: Keys,
) -> Option<&'v sonic_rs::Value> {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return Some(value);
    }
    if bytes[0] != b'/' {
        return None;
    }
    if bytes.len() == 1 {
        return Some(value);
    }

    let mut current = value;
    for segment in path[1..].split('/') {
        if current.is_array() {
            if let Some(index) = array_index(segment) {
                current = current.get(index)?;
                continue;
            }
        }
        current = object_get(current, &unescape(segment)?, keys)?;
    }
    Some(current)
}

fn do_parse(
    bytes: &[u8],
    keys: Keys,
    null: Atom,
    missing: Atom,
) -> Result<ResourceArc<ParsedDocument>, sonic_rs::Error> {
    let value: sonic_rs::Value = sonic_rs::from_slice(bytes)?;
    Ok(ResourceArc::new(ParsedDocument {
        value,
        keys,
        null,
        missing,
    }))
}

/// Build the `{:error, _}` term for a parse failure. The vendored sonic-rs caps
/// nesting; surface that as `:nesting_too_deep` for parity with get/encode.
/// Other errors keep the sonic-rs message string, minus the excerpt of the
/// input it appends after a blank line: those bytes can be anything the caller
/// was sent, and the message ends up in logs and crash reports.
#[inline]
pub(crate) fn parse_error_term<'a>(env: Env<'a>, err: &sonic_rs::Error) -> Term<'a> {
    let err_raw = atoms::error().as_c_arg();
    if err.is_recursion_limit() {
        make_tuple2(env, err_raw, atoms::nesting_too_deep().as_c_arg())
    } else {
        let message = err.to_string();
        let message = message
            .split_once("\n\n")
            .map_or(&*message, |(head, _)| head);
        make_tuple2(env, err_raw, message.encode(env).as_c_arg())
    }
}

#[rustler::nif]
fn parse<'a>(env: Env<'a>, json: Binary) -> Term<'a> {
    match do_parse(
        json.as_slice(),
        Keys::Repeatable,
        atoms::nil(),
        atoms::nil(),
    ) {
        Ok(resource) => {
            schedule::consume_timeslice(env, timeslice_percent(json.len()));
            make_tuple2(env, atoms::ok().as_c_arg(), resource.encode(env).as_c_arg())
        }
        Err(e) => parse_error_term(env, &e),
    }
}

#[rustler::nif(schedule = "DirtyCpu")]
fn parse_dirty<'a>(env: Env<'a>, json: Binary) -> Term<'a> {
    match do_parse(
        json.as_slice(),
        Keys::Repeatable,
        atoms::nil(),
        atoms::nil(),
    ) {
        Ok(resource) => make_tuple2(env, atoms::ok().as_c_arg(), resource.encode(env).as_c_arg()),
        Err(e) => parse_error_term(env, &e),
    }
}

#[rustler::nif]
fn parse_opts<'a>(
    env: Env<'a>,
    json: Binary,
    unique_keys: bool,
    null: Atom,
    missing: Atom,
) -> Term<'a> {
    match do_parse(json.as_slice(), key_policy(unique_keys), null, missing) {
        Ok(resource) => {
            schedule::consume_timeslice(env, timeslice_percent(json.len()));
            make_tuple2(env, atoms::ok().as_c_arg(), resource.encode(env).as_c_arg())
        }
        Err(e) => parse_error_term(env, &e),
    }
}

#[rustler::nif(schedule = "DirtyCpu")]
fn parse_opts_dirty<'a>(
    env: Env<'a>,
    json: Binary,
    unique_keys: bool,
    null: Atom,
    missing: Atom,
) -> Term<'a> {
    match do_parse(json.as_slice(), key_policy(unique_keys), null, missing) {
        Ok(resource) => make_tuple2(env, atoms::ok().as_c_arg(), resource.encode(env).as_c_arg()),
        Err(e) => parse_error_term(env, &e),
    }
}

#[rustler::nif]
fn get<'a>(env: Env<'a>, doc: ResourceArc<ParsedDocument>, path: &str) -> Term<'a> {
    let ok_raw = atoms::ok().as_c_arg();
    let err_raw = atoms::error().as_c_arg();
    let no_such_field = atoms::no_such_field().as_c_arg();
    let nesting_too_deep = atoms::nesting_too_deep().as_c_arg();
    let mut nodes = 0usize;
    let result = match pointer_lookup(&doc.value, path, doc.keys) {
        Some(value) => {
            match value_to_term(env, value, doc.null.as_c_arg(), MAX_DEPTH, &mut nodes) {
                Some(term) => make_tuple2(env, ok_raw, term.as_c_arg()),
                None => make_tuple2(env, err_raw, nesting_too_deep),
            }
        }
        None => make_tuple2(env, err_raw, no_such_field),
    };
    consume_timeslice_nodes(env, nodes);
    result
}

/// Cached raw atoms for the per-path result tuples in `get_many`.
struct ResultAtoms {
    ok: ERL_NIF_TERM,
    err: ERL_NIF_TERM,
    no_such_field: ERL_NIF_TERM,
    nesting_too_deep: ERL_NIF_TERM,
}

#[inline]
fn get_one_result(
    env: Env,
    doc: &ParsedDocument,
    path: &str,
    atoms: &ResultAtoms,
    nodes: &mut usize,
) -> ERL_NIF_TERM {
    match pointer_lookup(&doc.value, path, doc.keys) {
        Some(value) => match value_to_term(env, value, doc.null.as_c_arg(), MAX_DEPTH, nodes) {
            Some(term) => make_tuple2(env, atoms.ok, term.as_c_arg()).as_c_arg(),
            None => make_tuple2(env, atoms.err, atoms.nesting_too_deep).as_c_arg(),
        },
        None => make_tuple2(env, atoms.err, atoms.no_such_field).as_c_arg(),
    }
}

#[rustler::nif]
fn get_many<'a>(
    env: Env<'a>,
    doc: ResourceArc<ParsedDocument>,
    paths: ListIterator<'a>,
) -> NifResult<Term<'a>> {
    let result_atoms = ResultAtoms {
        ok: atoms::ok().as_c_arg(),
        err: atoms::error().as_c_arg(),
        no_such_field: atoms::no_such_field().as_c_arg(),
        nesting_too_deep: atoms::nesting_too_deep().as_c_arg(),
    };
    let mut nodes = 0usize;
    let mut acc = TermAcc::new();

    for path_term in paths {
        // Non-binary (or non-UTF-8) path entries are caller bugs: badarg.
        let path: &str = path_term.decode()?;
        acc.push(get_one_result(env, &doc, path, &result_atoms, &mut nodes));
    }

    consume_timeslice_nodes(env, nodes);
    Ok(acc.into_list(env))
}

#[rustler::nif]
fn array_length<'a>(env: Env<'a>, doc: ResourceArc<ParsedDocument>, path: &str) -> Term<'a> {
    match pointer_lookup(&doc.value, path, doc.keys).and_then(|v| v.as_array()) {
        Some(array) => (array.len() as u64).encode(env),
        _ => doc.missing.to_term(env),
    }
}

#[rustler::nif]
fn decode<'a>(env: Env<'a>, json: Binary<'a>) -> Term<'a> {
    let input_term = json.encode(env).as_c_arg();
    let result = native_decode::decode_to_term(
        env,
        input_term,
        json.as_slice(),
        Strings::Borrow,
        ObjectKeys::Binary,
        Floats::Native,
        atoms::nil().as_c_arg(),
    );
    schedule::consume_timeslice(env, timeslice_percent(json.len()));
    result
}

#[rustler::nif(schedule = "DirtyCpu")]
fn decode_dirty<'a>(env: Env<'a>, json: Binary<'a>) -> Term<'a> {
    let input_term = json.encode(env).as_c_arg();
    native_decode::decode_to_term(
        env,
        input_term,
        json.as_slice(),
        Strings::Borrow,
        ObjectKeys::Binary,
        Floats::Native,
        atoms::nil().as_c_arg(),
    )
}

#[rustler::nif]
fn decode_opts<'a>(
    env: Env<'a>,
    json: Binary<'a>,
    copy_strings: bool,
    object_keys: ObjectKeys,
    floats: Floats,
    null: Atom,
) -> Term<'a> {
    let input_term = json.encode(env).as_c_arg();
    let result = native_decode::decode_to_term(
        env,
        input_term,
        json.as_slice(),
        decode_strings(copy_strings),
        object_keys,
        floats,
        null.as_c_arg(),
    );
    schedule::consume_timeslice(env, timeslice_percent(json.len()));
    result
}

#[rustler::nif(schedule = "DirtyCpu")]
fn decode_opts_dirty<'a>(
    env: Env<'a>,
    json: Binary<'a>,
    copy_strings: bool,
    object_keys: ObjectKeys,
    floats: Floats,
    null: Atom,
) -> Term<'a> {
    let input_term = json.encode(env).as_c_arg();
    native_decode::decode_to_term(
        env,
        input_term,
        json.as_slice(),
        decode_strings(copy_strings),
        object_keys,
        floats,
        null.as_c_arg(),
    )
}

/// `decode/2`'s `strings: :copy` as the builder's string mode.
#[inline]
fn decode_strings(copy_strings: bool) -> Strings {
    if copy_strings {
        Strings::Copy
    } else {
        Strings::Borrow
    }
}

// --- Pre-compiled pointers + fused parse/extract ---
//
// The common parse-once-extract-once workload uses a *fixed* set of JSON
// Pointer paths known at startup. Compiling those paths once (segment split,
// `~`-unescape, index-vs-key classification) lets the per-request call skip all
// per-path string work — roughly halving extraction time — and fusing the parse
// and the extraction into one NIF call avoids materializing a document handle.

/// Pre-split a single JSON Pointer into segments. A numeric segment is stored as
/// `Num`, keeping both the parsed index and the literal key so the lookup can
/// pick the right interpretation per node (array index vs. object key) —
/// matching the runtime behaviour of `pointer_lookup`.
fn compile_one(path: &str) -> NifResult<Vec<PathSeg>> {
    let mut segs = Vec::new();
    // Torque treats both empty and slash-only pointers as the document root.
    if path.is_empty() || path == "/" {
        return Ok(segs);
    }
    // Reject non-pointers before slicing. A multibyte leading character could
    // otherwise panic inside the NIF.
    let rest = match path.strip_prefix('/') {
        Some(rest) => rest,
        None => return Err(rustler::Error::BadArg),
    };
    for segment in rest.split('/') {
        let key = unescape(segment)
            .ok_or(rustler::Error::BadArg)?
            .into_owned();
        match array_index(segment) {
            Some(idx) => segs.push(PathSeg::Num { idx, key }),
            None => segs.push(PathSeg::Key(key)),
        }
    }
    Ok(segs)
}

#[rustler::nif]
fn compile_paths<'a>(
    env: Env<'a>,
    paths: ListIterator<'a>,
    unique_keys: bool,
    validate: bool,
    null: Atom,
    missing: Atom,
) -> NifResult<Term<'a>> {
    let mut out = Vec::new();
    let mut plan = sonic_rs::extract::ExtractPlan::new();
    for pt in paths {
        // Non-binary (or non-UTF-8) entries are caller bugs: badarg. Silently
        // compiling them (e.g. as "") would return the whole document.
        let p: &str = pt.decode()?;
        let segs = compile_one(p)?;
        // The plan borrows segments and copies only new keys.
        plan.add_path(plan_segs(&segs));
        out.push(segs);
    }
    plan.finish();
    Ok(ResourceArc::new(CompiledPaths {
        paths: out,
        plan,
        keys: key_policy(unique_keys),
        validate: if validate {
            Validate::Yes
        } else {
            Validate::No
        },
        null,
        missing,
    })
    .encode(env))
}

/// Borrows compiled path segments for plan construction.
fn plan_segs(
    segs: &[PathSeg],
) -> impl ExactSizeIterator<Item = sonic_rs::extract::Seg<'_>> + use<'_> {
    segs.iter().map(|s| match s {
        PathSeg::Key(k) => Seg::Key(k),
        PathSeg::Num { idx, key } => Seg::Index { idx: *idx, key },
    })
}

/// Extract all compiled paths from a parsed document into a result list term,
/// substituting the document's `missing` term for missing fields and
/// depth-exceeded values.
#[inline]
fn extract_compiled<'a>(
    env: Env<'a>,
    doc: &ParsedDocument,
    compiled: &CompiledPaths,
    nodes: &mut usize,
) -> Term<'a> {
    let null = doc.null.as_c_arg();
    let missing = doc.missing.as_c_arg();
    let mut acc = TermAcc::with_hint(compiled.paths.len());
    for segs in compiled.paths.iter() {
        let r = match pointer_lookup_compiled(&doc.value, segs, compiled.keys) {
            Some(v) => value_to_term(env, v, null, MAX_DEPTH, nodes)
                .map(|t| t.as_c_arg())
                .unwrap_or(missing),
            None => missing,
        };
        acc.push(r);
    }
    acc.into_list(env)
}

/// Builds the term of a string that lies in `input`, borrowing it when
/// requested and safe.
#[inline]
fn extracted_str_term(
    env: Env,
    input_term: ERL_NIF_TERM,
    input: &[u8],
    s: &[u8],
    borrow: bool,
) -> ERL_NIF_TERM {
    // ERTS copies a slice this short onto the heap anyway, so building the
    // heap binary here skips its sub-binary bookkeeping.
    if borrow && s.len() > ERTS_ONHEAP_BINARY_LIMIT {
        if let Some(offset) = (s.as_ptr() as usize).checked_sub(input.as_ptr() as usize) {
            if let Some(room) = input.len().checked_sub(offset) {
                if s.len() <= room {
                    // SAFETY: `input_term` is the binary `input` reads, and
                    // the slice was just checked to lie inside it.
                    return unsafe {
                        enif_make_sub_binary(env.as_c_arg(), input_term, offset, s.len())
                    };
                }
            }
        }
    }
    let mut binary = NewBinary::new(env, s.len());
    binary.as_mut_slice().copy_from_slice(s);
    let term: Term = binary.into();
    term.as_c_arg()
}

/// ERTS keeps binaries up to this size on the process heap.
const ERTS_ONHEAP_BINARY_LIMIT: usize = 64;

/// Inputs at or under this are borrowed from whatever is taken out of them.
/// A binary this size is a single allocation whose cost is about what the refc
/// bookkeeping for one extracted string is, so refusing to pin it buys nothing
/// and costs a copy. The request-shaped documents this path is tuned on - a
/// 1.9 KB OpenRTB bid request - sit well inside it.
const BORROW_ANY_INPUT: usize = 4096;

/// Otherwise, extracted strings must cover this fraction of the input.
const BORROW_INPUT_FRACTION: usize = 4;

/// Whether extracted values should point into the caller's binary.
///
/// A sub-binary keeps the whole input alive for as long as any string cut from
/// it survives. That is the trade `decode/1` makes and worth making there,
/// since a decoded document holds most of its input anyway. One-shot
/// extraction is the opposite shape - it exists to answer a few paths and drop
/// the document - and a 100-byte user agent taken from a 400 KB feed pinned
/// all 400 KB of it, which `process_info(:binary)` reports and a bidder
/// running a million of these a second pays for.
///
/// The answer is per call rather than per string, so a result list is either
/// all borrowed or all copied. It weighs what the results hold against the
/// input they would keep alive, so a selected container counts for its whole
/// span.
///
/// `borrowed_len` is called only for an input large enough for the answer to
/// depend on it. A smaller input's strings become terms as they are parsed.
#[inline]
fn borrow_input(input_len: usize, borrowed_len: impl FnOnce() -> usize) -> bool {
    input_len <= BORROW_ANY_INPUT
        || borrowed_len().saturating_mul(BORROW_INPUT_FRACTION) >= input_len
}

/// Source bytes per built term, for charging the terms of a selected
/// container by its span. See `NODES_PER_REDUCTION`.
const BYTES_PER_NODE: usize = 8;

/// A selected value whose term waits for the walk to end.
#[derive(Clone, Copy)]
enum Pending {
    /// A string, `len` bytes of the input from `start`, until the batch knows
    /// whether it may borrow the input.
    Str { start: usize, len: usize },
    /// A container, until the builder that holds its term is free again. It
    /// is the builder's `root`-th document and spans `start..end` of the
    /// input.
    Container {
        root: usize,
        start: usize,
        end: usize,
    },
}

/// A [`Pending`] value and the slot it was stored in.
#[derive(Clone, Copy)]
struct Deferred {
    slot: usize,
    value: Pending,
    /// Cleared when a later value or a repeated key replaced it.
    stands: bool,
}

/// What a result slot holds, tracked only while keys may repeat.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Empty,
    Term,
    Deferred,
}

/// Scratch for one fused extraction.
struct ExtractBufs {
    /// The result terms by slot.
    terms: Vec<ERL_NIF_TERM>,
    deferred: Vec<Deferred>,
    states: Vec<SlotState>,
}

thread_local! {
    /// Reused across calls on each scheduler thread, like `DECODE_BUFS`, and
    /// borrowed around it: the two are never borrowed in the other order.
    static EXTRACT_BUFS: RefCell<ExtractBufs> = const {
        RefCell::new(ExtractBufs {
            terms: Vec::new(),
            deferred: Vec::new(),
            states: Vec::new(),
        })
    };
}

/// Builds each result term as the extraction walk parses its value.
struct TermSink<'env, 'bufs> {
    env: Env<'env>,
    input_term: ERL_NIF_TERM,
    input: &'bufs [u8],
    null: ERL_NIF_TERM,
    missing: ERL_NIF_TERM,
    bufs: &'bufs mut ExtractBufs,
    /// The input is small enough to borrow from whatever the results hold, so
    /// strings need not wait for the walk to end.
    borrow_now: bool,
    /// Keys may repeat, so a slot can be stored more than once.
    track: bool,
    nodes: usize,
}

impl TermSink<'_, '_> {
    #[inline]
    fn store(&mut self, slot: usize, term: ERL_NIF_TERM) {
        self.bufs.terms[slot] = term;
        if self.track {
            self.bufs.states[slot] = SlotState::Term;
        }
    }

    #[inline]
    fn defer(&mut self, slot: usize, value: Pending) {
        self.bufs.deferred.push(Deferred {
            slot,
            value,
            stands: true,
        });
        if self.track {
            self.bufs.states[slot] = SlotState::Deferred;
        }
    }
}

impl<'de> Results<'de> for TermSink<'_, '_> {
    // Inlined into each arm of the walk that parses a value, where the
    // variant is known and this match folds away.
    #[inline(always)]
    fn put(&mut self, slot: usize, value: Extracted<'de>) {
        let env = self.env;
        let term = match value {
            // A string the parser never had to unescape is still in the
            // caller's binary, so the term can point at it rather than pay a
            // copy into a `Value` and another out of it - as long as keeping
            // the input behind it is worth that.
            Extracted::Str(s) if self.borrow_now => {
                extracted_str_term(env, self.input_term, self.input, s.as_bytes(), true)
            }
            Extracted::Str(s) => {
                // Integer arithmetic, as in `InputRef::offset_within`.
                let start = (s.as_ptr() as usize).wrapping_sub(self.input.as_ptr() as usize);
                return self.defer(
                    slot,
                    Pending::Str {
                        start,
                        len: s.len(),
                    },
                );
            }
            Extracted::Visited { root, start, end } => {
                return self.defer(slot, Pending::Container { root, start, end });
            }
            Extracted::U64(n) => n.encode(env).as_c_arg(),
            Extracted::I64(n) => n.encode(env).as_c_arg(),
            Extracted::F64(n) => n.encode(env).as_c_arg(),
            Extracted::BigInt(raw) => native_decode::bignum_term(env, raw).unwrap_or(self.missing),
            Extracted::Bool(true) => atoms::r#true().as_c_arg(),
            Extracted::Bool(false) => atoms::r#false().as_c_arg(),
            Extracted::Null => self.null,
            Extracted::Value(v) => value_to_term(env, &v, self.null, MAX_DEPTH, &mut self.nodes)
                .map(|t| t.as_c_arg())
                .unwrap_or(self.missing),
        };
        self.store(slot, term);
    }

    fn clear(&mut self, slot: usize) {
        self.bufs.terms[slot] = self.missing;
        if self.track {
            self.bufs.states[slot] = SlotState::Empty;
        }
    }

    fn is_set(&self, slot: usize) -> bool {
        self.track && self.bufs.states[slot] != SlotState::Empty
    }
}

/// Re-parses the deferred containers with copied strings, returning each
/// one's term by root index. Containers are built before the batch knows
/// whether it may borrow. The answer is no when their spans total under a
/// quarter of the input, or when a duplicate key dropped members from one;
/// selected containers never nest, so this parse covers at most the input
/// again.
#[cold]
fn rebuild_copied(
    bytes: &[u8],
    deferred: &[Deferred],
    builder: &mut TermBuilder,
) -> Vec<ERL_NIF_TERM> {
    let mut terms = builder.roots().to_vec();
    builder.set_strings(Strings::Copy);
    for d in deferred.iter().filter(|d| d.stands) {
        let Pending::Container { root, start, end } = d.value else {
            continue;
        };
        // These bytes already parsed once, so this cannot fail; if it somehow
        // did, the borrowed term is still a correct value.
        if sonic_rs::parse_into_visitor(&bytes[start..end], builder).is_ok() {
            if let Some(&term) = builder.roots().last() {
                terms[root] = term;
            }
        }
    }
    terms
}

/// Parses once and returns the result term with the number of bytes reached.
/// Selected values are built directly; other regions are parsed or skipped
/// according to the compiled validation policy.
#[inline]
fn do_parse_get_many_nil<'a>(
    env: Env<'a>,
    input_term: ERL_NIF_TERM,
    bytes: &[u8],
    compiled: &CompiledPaths,
    nodes: &mut usize,
) -> Term<'a> {
    EXTRACT_BUFS.with(|cell| {
        let mut bufs = cell.borrow_mut();
        let term = extract_terms(env, input_term, bytes, compiled, &mut bufs, nodes);
        // The terms live in the environment; the handles here are dead now.
        release(&mut bufs.terms);
        release(&mut bufs.deferred);
        release(&mut bufs.states);
        term
    })
}

/// Walks `bytes` through the compiled plan and builds the result term, with
/// `bufs` as the call's scratch.
fn extract_terms<'a>(
    env: Env<'a>,
    input_term: ERL_NIF_TERM,
    bytes: &[u8],
    compiled: &CompiledPaths,
    bufs: &mut ExtractBufs,
    nodes: &mut usize,
) -> Term<'a> {
    let null = compiled.null.as_c_arg();
    let missing = compiled.missing.as_c_arg();
    let slots = compiled.plan.slots();
    let track = compiled.keys == Keys::Repeatable;
    bufs.terms.clear();
    bufs.terms.resize(slots, missing);
    bufs.deferred.clear();
    bufs.states.clear();
    if track {
        bufs.states.resize(slots, SlotState::Empty);
    }

    with_term_builder::<BinaryKeys, _>(
        env,
        input_term,
        bytes,
        Strings::Borrow,
        null,
        Floats::Native,
        |builder| {
            let mut sink = TermSink {
                env,
                input_term,
                input: bytes,
                null,
                missing,
                bufs,
                borrow_now: bytes.len() <= BORROW_ANY_INPUT,
                track,
                nodes: 0,
            };
            if let Err(e) = sonic_rs::extract::extract_into(
                bytes,
                &compiled.plan,
                compiled.validate,
                compiled.keys,
                builder,
                &mut sink,
            ) {
                return builder_error_term(env, builder, &e);
            }
            *nodes += sink.nodes;
            let ExtractBufs {
                terms,
                deferred,
                states,
            } = sink.bufs;

            // With repeatable keys, a deferred value stands only if it is
            // the last thing stored in its slot.
            if track {
                for d in deferred.iter_mut().rev() {
                    d.stands = states[d.slot] == SlotState::Deferred;
                    states[d.slot] = SlotState::Term;
                }
            }
            // A container that lost members to a duplicate key spans bytes no
            // result holds, so after one, containers add nothing.
            let spans_count = !builder.dropped_members();
            let borrow = borrow_input(bytes.len(), || {
                deferred
                    .iter()
                    .filter(|d| d.stands)
                    .map(|d| match d.value {
                        Pending::Str { len, .. } => len,
                        Pending::Container { start, end, .. } if spans_count => end - start,
                        Pending::Container { .. } => 0,
                    })
                    .sum()
            });
            let rebuilt = (!borrow && builder.borrowed() > 0)
                .then(|| rebuild_copied(bytes, deferred, builder));
            for d in deferred.iter().filter(|d| d.stands) {
                terms[d.slot] = match d.value {
                    Pending::Str { start, len } => {
                        let end = start.saturating_add(len);
                        match bytes.get(start..end) {
                            Some(s) => extracted_str_term(env, input_term, bytes, s, borrow),
                            None => missing,
                        }
                    }
                    Pending::Container { root, start, end } => {
                        *nodes += (end - start) / BYTES_PER_NODE;
                        match &rebuilt {
                            Some(terms) => terms[root],
                            None => builder.roots()[root],
                        }
                    }
                };
            }
            // A repeated path's result is its first occurrence's term, so it
            // adds neither borrowed bytes nor work.
            for Repeat { slot, first } in compiled.plan.repeats() {
                terms[slot] = terms[first];
            }
            make_tuple2(
                env,
                atoms::ok().as_c_arg(),
                make_list(env, terms).as_c_arg(),
            )
        },
    )
}

#[rustler::nif]
fn parse_get_many_nil<'a>(
    env: Env<'a>,
    json: Binary<'a>,
    compiled: ResourceArc<CompiledPaths>,
) -> Term<'a> {
    let mut nodes = 0usize;
    let input_term = json.to_term(env).as_c_arg();
    let result = do_parse_get_many_nil(env, input_term, json.as_slice(), &compiled, &mut nodes);
    // Timeslice fractions accumulate: bytes cover the parse, nodes the extraction.
    schedule::consume_timeslice(env, timeslice_percent(json.len()));
    consume_timeslice_nodes(env, nodes);
    result
}

#[rustler::nif(schedule = "DirtyCpu")]
fn parse_get_many_nil_dirty<'a>(
    env: Env<'a>,
    json: Binary<'a>,
    compiled: ResourceArc<CompiledPaths>,
) -> Term<'a> {
    let mut nodes = 0usize;
    let input_term = json.to_term(env).as_c_arg();
    do_parse_get_many_nil(env, input_term, json.as_slice(), &compiled, &mut nodes)
}

#[inline]
fn pointer_lookup_compiled<'v>(
    value: &'v sonic_rs::Value,
    segs: &[PathSeg],
    keys: Keys,
) -> Option<&'v sonic_rs::Value> {
    let mut current = value;
    for seg in segs {
        current = match seg {
            PathSeg::Key(k) => object_get(current, k, keys)?,
            PathSeg::Num { idx, key } => {
                if current.is_array() {
                    current.get(*idx)?
                } else {
                    object_get(current, key, keys)?
                }
            }
        };
    }
    Some(current)
}

#[rustler::nif]
fn get_many_nil_compiled<'a>(
    env: Env<'a>,
    doc: ResourceArc<ParsedDocument>,
    compiled: ResourceArc<CompiledPaths>,
) -> Term<'a> {
    let mut nodes = 0usize;
    let result = extract_compiled(env, &doc, &compiled, &mut nodes);
    consume_timeslice_nodes(env, nodes);
    result
}

#[rustler::nif]
fn get_many_nil<'a>(
    env: Env<'a>,
    doc: ResourceArc<ParsedDocument>,
    paths: ListIterator<'a>,
) -> NifResult<Term<'a>> {
    let null = doc.null.as_c_arg();
    let missing = doc.missing.as_c_arg();
    let mut nodes = 0usize;
    let mut acc = TermAcc::new();

    for path_term in paths {
        // Non-binary (or non-UTF-8) path entries are caller bugs: badarg.
        let path: &str = path_term.decode()?;
        let r = match pointer_lookup(&doc.value, path, doc.keys) {
            Some(value) => match value_to_term(env, value, null, MAX_DEPTH, &mut nodes) {
                Some(term) => term.as_c_arg(),
                None => missing,
            },
            None => missing,
        };
        acc.push(r);
    }

    consume_timeslice_nodes(env, nodes);
    Ok(acc.into_list(env))
}

#[cfg(test)]
mod extract_regressions {
    use sonic_rs::extract::{extract, ExtractPlan, Extracted, Keys, Seg, Validate};
    use sonic_rs::{JsonValueTrait, Value};

    fn owned(value: Option<Extracted<'_>>) -> Value {
        match value {
            Some(Extracted::Value(value)) => value,
            other => panic!("expected an owned value, got {other:?}"),
        }
    }

    fn numbers(json: &str, plan: &ExtractPlan) -> Vec<Option<u64>> {
        extract(json, plan, Validate::Yes, Keys::Repeatable)
            .unwrap()
            .into_iter()
            .map(|value| match value {
                Some(Extracted::U64(n)) => Some(n),
                None => None,
                other => panic!("expected an unsigned scalar, got {other:?}"),
            })
            .collect()
    }

    // These arena lifetime tests also run under Miri, including root selection,
    // selected subtrees sharing an arena, and error unwinding after allocation.
    #[test]
    fn selected_container_root_outlives_extraction() {
        let mut plan = ExtractPlan::new();
        plan.add_path(std::iter::empty());
        // A selected container with no longer path into it comes back as a
        // raw span; descending into it is what makes the root an arena value.
        plan.add_path([Seg::Index { idx: 0, key: "0" }].into_iter());
        for validate in [Validate::Yes, Validate::No] {
            let mut values = extract("[1]", &plan, validate, Keys::Repeatable).unwrap();
            let root = owned(values.swap_remove(0));
            let child = root.get(0).unwrap().clone();
            let clone = root.clone();
            drop(values);
            drop(root);
            assert_eq!(clone.get(0).unwrap().as_u64(), Some(1));
            drop(clone);
            assert_eq!(child.as_u64(), Some(1));
        }
    }

    #[test]
    fn selected_nested_containers_survive_independent_drops() {
        let mut plan = ExtractPlan::new();
        plan.add_path([Seg::Key("a")].into_iter());
        plan.add_path([Seg::Key("a"), Seg::Index { idx: 0, key: "0" }].into_iter());
        plan.add_path(
            [
                Seg::Key("a"),
                Seg::Index { idx: 1, key: "1" },
                Seg::Key("b"),
            ]
            .into_iter(),
        );
        plan.add_path([Seg::Key("a")].into_iter());
        for validate in [Validate::Yes, Validate::No] {
            let mut values = extract(
                r#"{"a":[[1],{"b":[2]}],"other":0}"#,
                &plan,
                validate,
                Keys::Repeatable,
            )
            .unwrap();
            let duplicate = owned(values.pop().unwrap());
            let nested = owned(values.pop().unwrap());
            let first = owned(values.pop().unwrap());
            drop(values);
            assert_eq!(duplicate.get(0).unwrap().get(0).unwrap().as_u64(), Some(1));
            drop(duplicate);
            assert_eq!(nested.get(0).unwrap().as_u64(), Some(2));
            drop(nested);
            assert_eq!(first.get(0).unwrap().as_u64(), Some(1));
        }
    }

    #[test]
    fn selected_container_errors_unwind_arenas() {
        let mut root = ExtractPlan::new();
        root.add_path(std::iter::empty());
        let mut nested = ExtractPlan::new();
        nested.add_path([Seg::Key("a")].into_iter());
        nested.add_path([Seg::Key("broken")].into_iter());
        for validate in [Validate::Yes, Validate::No] {
            for json in ["[1,", r#"{"a":[1],"b":[2,}"#] {
                assert!(extract(json, &root, validate, Keys::Repeatable).is_err());
            }
            assert!(extract(
                r#"{"a":[[1],{"b":[2]}],"broken":[2,}"#,
                &nested,
                validate,
                Keys::Repeatable,
            )
            .is_err());
        }
        assert!(extract("[1] x", &root, Validate::Yes, Keys::Repeatable).is_err());
    }

    #[test]
    fn numeric_plans_work_before_finish_and_after_more_paths() {
        let width = 40;
        let mut plan = ExtractPlan::new();
        // A key-only edge upgraded to numeric must share both result slots.
        plan.add_path([Seg::Key("4")].into_iter());
        for idx in (0..width).rev() {
            let key = idx.to_string();
            plan.add_path([Seg::Index { idx, key: &key }].into_iter());
        }
        plan.add_path([Seg::Index { idx: 4, key: "4" }].into_iter());
        let missing = usize::MAX.to_string();
        plan.add_path(
            [Seg::Index {
                idx: usize::MAX,
                key: &missing,
            }]
            .into_iter(),
        );
        let json = format!(
            "[{}]",
            (0..=width)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut expected = vec![Some(4)];
        expected.extend((0..width as u64).rev().map(Some));
        expected.extend([Some(4), None]);
        assert_eq!(numbers(&json, &plan), expected);
        plan.finish();
        assert_eq!(numbers(&json, &plan), expected);

        // Inserting below the largest existing index invalidates sorted order.
        let key = width.to_string();
        plan.add_path(
            [Seg::Index {
                idx: width,
                key: &key,
            }]
            .into_iter(),
        );
        expected.push(Some(width as u64));
        assert_eq!(numbers(&json, &plan), expected);
        plan.finish();
        assert_eq!(numbers(&json, &plan), expected);

        let object = format!(
            "{{{}}}",
            (0..=width)
                .map(|i| format!(r#""{i}":{}"#, i + 100))
                .collect::<Vec<_>>()
                .join(",")
        );
        let expected: Vec<_> = expected.into_iter().map(|n| n.map(|n| n + 100)).collect();
        assert_eq!(numbers(&object, &plan), expected);
    }
}
