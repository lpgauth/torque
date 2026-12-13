//! Prepared multi-path extraction for Torque.
//!
//! Plans are reused across documents. Selected values are parsed; unselected
//! regions are parsed or structurally skipped according to [`Validate`].
//! Repeatable keys are last-wins; [`Keys::Unique`] permits first-match early exit.
//! Each selected value goes to a [`Results`] sink from the code that parsed it.
//!
//! This Torque-owned module opts back into lints disabled by the vendored crate.
#![deny(warnings)]
#![deny(clippy::all)]

use std::sync::Arc;

use ahash::AHashMap;

use sonic_number::ParserNumber;

use crate::{
    error::{ErrorCode, Result},
    parser::Reference,
    parser::{is_integer_token, restore_neg_zero, Parser, MAX_PARSE_DEPTH},
    reader::{Read, Reader},
    util::utf8::from_utf8,
    value::shared::Shared,
    JsonInput, JsonValueTrait, JsonVisitor, Value,
};

/// Compiled pointer segment. Numeric tokens retain object-key and array-index
/// forms. Keys borrow from the compiled path; the plan copies only new keys.
#[derive(Debug, Clone, Copy)]
pub enum Seg<'a> {
    /// Matches an object key only.
    Key(&'a str),
    /// Matches an array index, or the same digits used as an object key.
    Index { idx: usize, key: &'a str },
}

/// Whether the regions no path selects are validated while being skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validate {
    /// Parses skipped regions, matching full-document validation.
    Yes,
    /// Uses structural SIMD skipping. Syntax errors inside unselected regions
    /// are not reported, but consumed UTF-8 and literals remain validated.
    No,
}

/// Whether object keys are promised to be unique.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    /// A key may repeat, and the last occurrence wins.
    Repeatable,
    /// No key repeats, so the first match stands.
    Unique,
}

#[derive(Debug, Default)]
struct Node {
    /// Parent in the key-edge tree; numeric edges alias those same children.
    parent: u32,
    /// Object-key edges in insertion order.
    keys: Vec<(String, u32)>,
    /// Array-index edges, sorted by `finish`; unfinished plans use `array_index`.
    indices: Vec<(usize, u32)>,
    indices_sorted: bool,
    /// Wide numeric nodes deduplicate during construction and support lookup
    /// before `finish`, or after more paths have been added.
    #[allow(clippy::box_collection)]
    array_index: Option<Box<AHashMap<usize, u32>>>,
    /// First result slot ending at this node; duplicates alias it in the plan.
    slot: Option<u32>,
    /// Wide-node key-to-position index, retained for extraction as well as
    /// construction.
    #[allow(clippy::box_collection)]
    index: Option<Box<AHashMap<String, u32>>>,
}

/// Compares two keys of equal length. Plan nodes are narrow and most document
/// keys are a few bytes long, so loading short keys directly beats a call to
/// `memcmp` for every plan key that happens to share the length.
#[inline(always)]
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    debug_assert_eq!(a.len(), b.len());
    let n = a.len();
    let u64_at = |s: &[u8], i: usize| u64::from_le_bytes(s[i..i + 8].try_into().unwrap());
    let u32_at = |s: &[u8], i: usize| u32::from_le_bytes(s[i..i + 4].try_into().unwrap());
    match n {
        // Two overlapping loads cover each range.
        8..=16 => u64_at(a, 0) == u64_at(b, 0) && u64_at(a, n - 8) == u64_at(b, n - 8),
        4..=7 => u32_at(a, 0) == u32_at(b, 0) && u32_at(a, n - 4) == u32_at(b, n - 4),
        1..=3 => a[0] == b[0] && a[n / 2] == b[n / 2] && a[n - 1] == b[n - 1],
        0 => true,
        _ => a == b,
    }
}

/// Immutable extraction plan built from an ordered path set.
#[derive(Debug)]
pub struct ExtractPlan {
    nodes: Vec<Node>,
    result_slots: Vec<usize>,
    has_aliases: bool,
}

/// Child count above which a node indexes its children instead of scanning
/// them. Below roughly sixteen the scan still wins, so this stays clear of it.
const INDEX_KEYS_ABOVE: usize = 32;

impl Default for ExtractPlan {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtractPlan {
    pub fn new() -> Self {
        Self {
            nodes: vec![Node::default()],
            result_slots: Vec::new(),
            has_aliases: false,
        }
    }

    /// Adds a path and assigns its result slot. Empty and duplicate paths keep
    /// distinct slots; paths beyond the parser nesting limit are not walked.
    pub fn add_path<'s>(&mut self, segs: impl ExactSizeIterator<Item = Seg<'s>>) {
        let slot = self.result_slots.len();
        self.result_slots.push(slot);
        if segs.len() > MAX_PARSE_DEPTH {
            return;
        }

        let mut cur = 0usize;
        for seg in segs {
            cur = match seg {
                Seg::Key(k) => self.child_for_key(cur, k),
                Seg::Index { idx, key } => {
                    // Share one child between the key and index interpretations.
                    let child = self.child_for_key(cur, key);
                    self.add_index(cur, idx, child as u32);
                    child
                }
            };
        }
        let terminal = self.nodes[cur].slot.get_or_insert(slot as u32);
        self.result_slots[slot] = *terminal as usize;
        self.has_aliases |= *terminal as usize != slot;
    }

    /// Number of result slots, one per added path.
    #[inline]
    pub fn slots(&self) -> usize {
        self.result_slots.len()
    }

    /// Each slot whose path repeats an earlier one, with the slot of that
    /// first occurrence. The walk fills only the first occurrence's slot.
    pub fn repeats(&self) -> impl Iterator<Item = Repeat> + '_ {
        let slots: &[usize] = if self.has_aliases {
            &self.result_slots
        } else {
            &[]
        };
        slots
            .iter()
            .enumerate()
            .filter(|&(slot, &first)| slot != first)
            .map(|(slot, &first)| Repeat { slot, first })
    }

    /// Prepares forward array walks and releases construction slack. Extraction
    /// also accepts unfinished plans, and paths may still be added afterwards.
    pub fn finish(&mut self) {
        for node in &mut self.nodes {
            node.indices.sort_unstable_by_key(|&(idx, _)| idx);
            node.indices_sorted = true;
        }
        self.nodes.shrink_to_fit();
    }

    fn add_index(&mut self, at: usize, idx: usize, child: u32) {
        let node = &mut self.nodes[at];
        if node.array_index.is_none() && node.indices.len() == INDEX_KEYS_ABOVE {
            node.array_index = Some(Box::new(node.indices.iter().copied().collect()));
        }
        if let Some(map) = node.array_index.as_mut() {
            match map.entry(idx) {
                std::collections::hash_map::Entry::Occupied(_) => return,
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(child);
                }
            }
        } else if node.indices.iter().any(|&(i, _)| i == idx) {
            // This scan is bounded by INDEX_KEYS_ABOVE, regardless of plan size.
            return;
        }
        if node.indices.last().is_some_and(|&(last, _)| last > idx) {
            node.indices_sorted = false;
        }
        node.indices.push((idx, child));
    }

    /// Returns the matching child and its position in `keys`; callers mark the
    /// position in their seen-set.
    #[inline]
    pub(crate) fn lookup(&self, at: usize, key: &str) -> Option<(usize, u32)> {
        let node = &self.nodes[at];
        if let Some(map) = node.index.as_ref() {
            let i = *map.get(key)? as usize;
            return Some((i, node.keys[i].1));
        }
        // One pass, returning the child directly: re-indexing `keys` after a
        // `position` cost the narrow nodes this scan exists to serve.
        for (i, (k, child)) in node.keys.iter().enumerate() {
            if k == key {
                return Some((i, *child));
            }
        }
        None
    }

    fn child_for_key(&mut self, at: usize, key: &str) -> usize {
        if let Some((_, child)) = self.lookup(at, key) {
            return child as usize;
        }
        if self.nodes[at].index.is_none() && self.nodes[at].keys.len() == INDEX_KEYS_ABOVE {
            // Index existing children once, then hash subsequent additions.
            let map: AHashMap<String, u32> = self.nodes[at]
                .keys
                .iter()
                .enumerate()
                .map(|(i, (k, _))| (k.clone(), i as u32))
                .collect();
            self.nodes[at].index = Some(Box::new(map));
        }

        self.nodes.push(Node {
            parent: at as u32,
            ..Node::default()
        });
        let child = self.nodes.len() - 1;
        let owned = key.to_string();
        let position = self.nodes[at].keys.len() as u32;
        if let Some(map) = self.nodes[at].index.as_mut() {
            map.insert(owned.clone(), position);
        }
        self.nodes[at].keys.push((owned, child as u32));
        child
    }
}

/// A path that repeats an earlier one in the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repeat {
    /// The repeated path's slot.
    pub slot: usize,
    /// The slot of the path's first occurrence, which holds the result.
    pub first: usize,
}

/// Extracted value. Unescaped strings may borrow the input, scalars are
/// returned bare, and containers own their storage through `Value` unless a
/// visitor built them.
#[derive(Debug, Clone)]
pub enum Extracted<'de> {
    /// Bytes inside the input, valid UTF-8, no escapes.
    Str(&'de str),
    U64(u64),
    I64(i64),
    /// Finite, with negative zero preserved.
    F64(f64),
    Bool(bool),
    Null,
    /// An integer literal outside the i64/u64 range, as its digits.
    BigInt(&'de str),
    /// Containers some longer path descends into, and strings that had to be
    /// unescaped into scratch space.
    Value(Value),
    /// A container [`extract_into`] parsed through the caller's visitor, which
    /// saw it as its `root`-th document. It spans `start..end` of the input.
    Visited {
        root: usize,
        start: usize,
        end: usize,
    },
}

/// Receives each selected value as the walk parses it.
///
/// The walk stores a value from the code that parsed it, which already knows
/// the value's variant. Staging results as `Option<Extracted>` and matching on
/// each one afterwards cost a 169-path request plan a quarter of the walk's
/// branch mispredictions and a blocked store forward per value.
///
/// Only the slot of a path's first occurrence is written;
/// [`ExtractPlan::repeats`] lists the others.
pub trait Results<'de> {
    /// Stores `value` in `slot`, replacing what the slot held.
    fn put(&mut self, slot: usize, value: Extracted<'de>);

    /// Empties `slot`. Called only when a key repeats under
    /// [`Keys::Repeatable`].
    fn clear(&mut self, slot: usize);

    /// Whether `slot` holds a value. Called only when a key repeats under
    /// [`Keys::Repeatable`].
    fn is_set(&self, slot: usize) -> bool;
}

impl<'de> Results<'de> for Vec<Option<Extracted<'de>>> {
    #[inline(always)]
    fn put(&mut self, slot: usize, value: Extracted<'de>) {
        self[slot] = Some(value);
    }

    #[inline]
    fn clear(&mut self, slot: usize) {
        self[slot] = None;
    }

    #[inline]
    fn is_set(&self, slot: usize) -> bool {
        self[slot].is_some()
    }
}

/// Extracts every planned path in insertion order. Missing paths return `None`.
pub fn extract<'de, Input: JsonInput<'de>>(
    json: Input,
    plan: &ExtractPlan,
    validate: Validate,
    keys: Keys,
) -> Result<Vec<Option<Extracted<'de>>>> {
    let mut out: Vec<Option<Extracted<'de>>> = vec![None; plan.slots()];
    walk(json, plan, validate, keys, Arena, &mut out)?;
    for Repeat { slot, first } in plan.repeats() {
        out[slot] = out[first].clone();
    }
    Ok(out)
}

/// Walks `json` once and hands each selected value to `out`. A selected
/// container with no planned descendants is parsed through `visitor`, one
/// visitor document per container, and reported as [`Extracted::Visited`].
/// Containers that other paths descend into are still built as `Value`s.
pub fn extract_into<'de, Input, V, O>(
    json: Input,
    plan: &ExtractPlan,
    validate: Validate,
    keys: Keys,
    visitor: &mut V,
    out: &mut O,
) -> Result<()>
where
    Input: JsonInput<'de>,
    V: JsonVisitor<'de>,
    O: Results<'de>,
{
    let containers = Visit { visitor, roots: 0 };
    walk(json, plan, validate, keys, containers, out)
}

/// Builds selected containers that no planned path descends into.
trait Containers<'de> {
    fn container<R: Reader<'de>>(
        &mut self,
        parser: &mut Parser<R>,
        strbuf: &mut Vec<u8>,
        depth: usize,
    ) -> Result<Extracted<'de>>;
}

/// Builds containers as arena-backed `Value`s.
struct Arena;

impl<'de> Containers<'de> for Arena {
    #[inline]
    fn container<R: Reader<'de>>(
        &mut self,
        parser: &mut Parser<R>,
        strbuf: &mut Vec<u8>,
        depth: usize,
    ) -> Result<Extracted<'de>> {
        parse_value_in_place(parser, strbuf, depth)
    }
}

/// Hands containers to a caller's visitor.
struct Visit<'v, V> {
    visitor: &'v mut V,
    roots: usize,
}

impl<'de, V: JsonVisitor<'de>> Containers<'de> for Visit<'_, V> {
    // Out of line: inlining the visitor's parse into `Extractor::value` costs
    // the scalar path registers, and a container is never cheap enough for
    // the call to show.
    #[inline(never)]
    fn container<R: Reader<'de>>(
        &mut self,
        parser: &mut Parser<R>,
        strbuf: &mut Vec<u8>,
        depth: usize,
    ) -> Result<Extracted<'de>> {
        let start = parser.read.index();
        parser.parse_dom(self.visitor, Some(strbuf), depth)?;
        let root = self.roots;
        self.roots += 1;
        Ok(Extracted::Visited {
            root,
            start,
            end: parser.read.index(),
        })
    }
}

/// Extracts each plan terminal once. Duplicate paths share a terminal, so only
/// the slot of each one's first occurrence is populated.
fn walk<'de, Input: JsonInput<'de>, C: Containers<'de>, O: Results<'de>>(
    json: Input,
    plan: &ExtractPlan,
    validate: Validate,
    keys: Keys,
    containers: C,
    out: &mut O,
) -> Result<()> {
    let slice = json.to_u8_slice();
    // `Value` stores offsets in `u32`, so enforce the same bound as full parsing.
    if slice.len() > u32::MAX as usize {
        return Err(crate::error::make_error(format!(
            "Only support JSON less than 4 GB, the input JSON is too large here, len is {}",
            slice.len()
        )));
    }
    let reader = Read::new(slice, false);
    let mut parser = Parser::new(reader);

    // Escaped strings share this scratch buffer. Documents without escapes do
    // not allocate it.
    let mut strbuf = Vec::new();
    let mut ex = Extractor {
        plan,
        out,
        containers,
        checked: validate == Validate::Yes,
        first_wins: keys == Keys::Unique,
        stamps: Vec::new(),
        generation: 0,
        live: Vec::new(),
    };
    ex.value(&mut parser, &mut strbuf, 0, 0)?;

    if validate == Validate::Yes {
        // Match full parsing's trailing-content check.
        parser.parse_trailing()?;
    }

    let index = parser.read.index();
    if json.need_utf8_valid() {
        from_utf8(&slice[..index])?;
    }
    Ok(())
}

/// Plan keys a single object can track in one word.
const INLINE_SEEN: usize = 64;

/// Records which of a plan node's keys the object being walked has already
/// supplied, so a repeated key is recognised at any plan width.
enum Seen {
    /// Bit per plan key, for nodes up to `INLINE_SEEN` keys wide.
    Inline(u64),
    /// Stamp written into `Extractor::stamps` at each child's node index.
    /// Wider nodes cost one scratch allocation for the whole extraction
    /// rather than a bitset per object.
    Stamped(u32),
}

const UNLINKED: u32 = u32::MAX;

/// Intrusive lists of result-bearing branches. Zero ends a child list because
/// the root is never a child; UNLINKED distinguishes its last entry from a node
/// not in a list. Cleared branches can remain linked until their parent clears.
#[derive(Clone, Copy)]
struct Live {
    child: u32,
    next: u32,
}

struct Extractor<'p, 'o, C, O> {
    plan: &'p ExtractPlan,
    out: &'o mut O,
    containers: C,
    checked: bool,
    first_wins: bool,
    /// Stamp per plan node, indexed by node id. Empty until a node wider than
    /// `INLINE_SEEN` is entered, so narrow plans never allocate it.
    stamps: Vec<u32>,
    /// Stamp handed to the most recently entered wide object.
    generation: u32,
    /// Initialized from existing results only on the first repeated key. The
    /// duplicate-free request path never allocates or maintains these lists.
    live: Vec<Live>,
}

impl<'de, C: Containers<'de>, O: Results<'de>> Extractor<'_, '_, C, O> {
    /// Prepares duplicate tracking for an object whose plan node has `keys`
    /// planned keys.
    #[inline]
    fn new_seen(&mut self, keys: usize) -> Seen {
        if keys <= INLINE_SEEN {
            return Seen::Inline(0);
        }
        if self.stamps.is_empty() {
            let nodes = self.plan.nodes.len();
            self.stamps = vec![0; nodes];
        }
        // One stamp per wide object entered, so this is bounded by the
        // document's `{` count and the 4 GB input cap keeps it under u32::MAX.
        self.generation += 1;
        Seen::Stamped(self.generation)
    }

    /// Records plan key `i`, whose child node is `child`, as supplied by the
    /// object being walked. Reports whether it had already been supplied.
    #[inline]
    fn mark(&mut self, seen: &mut Seen, i: usize, child: u32) -> bool {
        match seen {
            Seen::Inline(bits) => {
                let bit = 1u64 << i;
                let already = *bits & bit != 0;
                *bits |= bit;
                already
            }
            Seen::Stamped(generation) => {
                let slot = &mut self.stamps[child as usize];
                let already = *slot == *generation;
                *slot = *generation;
                already
            }
        }
    }

    /// Skips a value no path selects.
    #[inline(always)]
    fn skip<R: Reader<'de>>(&self, parser: &mut Parser<R>, depth: usize) -> Result<()> {
        if self.checked {
            parser.skip_one_value_at(true, depth).map(|_| ())
        } else {
            parser.skip_one_unchecked(depth)
        }
    }

    /// Handles the current parser value for one plan node. `depth` is shared by
    /// planned descent, skipped regions, and selected subtrees so extraction
    /// enforces the full parser's single nesting budget.
    fn value<R: Reader<'de>>(
        &mut self,
        parser: &mut Parser<R>,
        strbuf: &mut Vec<u8>,
        node: u32,
        depth: usize,
    ) -> Result<()> {
        let n = &self.plan.nodes[node as usize];

        // A terminal node needs the whole value.
        if let Some(slot) = n.slot {
            let slot = slot as usize;
            if n.keys.is_empty() {
                match parser.skip_space_peek() {
                    Some(b'{' | b'[') => {
                        let value = self.containers.container(parser, strbuf, depth)?;
                        self.out.put(slot, value);
                    }
                    peeked => {
                        let out = &mut *self.out;
                        parse_scalar(parser, strbuf, peeked, |value| out.put(slot, value))?;
                    }
                }
                if !self.live.is_empty() {
                    self.activate(node);
                }
                return Ok(());
            }
            // One requested path prefixes another: resolve the longer paths
            // from the built value. Only owned container values can have
            // planned descendants.
            let value = parse_value_in_place(parser, strbuf, depth)?;
            if !self.live.is_empty() {
                self.activate(node);
            }
            if let Extracted::Value(v) = &value {
                self.descend_value(v, node);
            }
            self.out.put(slot, value);
            return Ok(());
        }

        match parser.skip_space_peek() {
            Some(b'{') if !n.keys.is_empty() => self.object(parser, strbuf, node, depth),
            Some(b'[') if !n.indices.is_empty() => self.array(parser, strbuf, node, depth),
            Some(_) => {
                parser.skip_one_value_at(self.checked, depth)?;
                Ok(())
            }
            None => Err(parser.error(ErrorCode::EofWhileParsing)),
        }
    }

    fn object<R: Reader<'de>>(
        &mut self,
        parser: &mut Parser<R>,
        strbuf: &mut Vec<u8>,
        node: u32,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_PARSE_DEPTH {
            return Err(parser.error(ErrorCode::RecursionLimitExceeded));
        }
        parser.read.eat(1);
        match parser.skip_space() {
            Some(b'"') => {}
            Some(b'}') => return Ok(()),
            _ => return Err(parser.error(ErrorCode::ExpectObjectKeyOrEnd)),
        }

        // Resolve once: the plan is immutable, and checking the index per key
        // measurably penalizes narrow nodes.

        let plan_node = &self.plan.nodes[node as usize];
        let keys = plan_node.keys.as_slice();
        let index = plan_node.index.as_deref();

        let wanted = keys.len();
        let skip_rest = self.first_wins && !self.checked;
        let mut seen = self.new_seen(wanted);
        let mut found = 0usize;
        loop {
            let matched = {
                let key = parser.parse_str(strbuf)?;
                let key: &str = &key;
                match index {
                    Some(map) => map.get(key).map(|&i| (i as usize, keys[i as usize].1)),
                    None => keys
                        .iter()
                        .position(|(k, _)| k.len() == key.len() && same_bytes(k.as_bytes(), key.as_bytes()))
                        .map(|i| (i, keys[i].1)),
                }
            };
            parser.parse_object_clo()?;

            match matched {
                Some((i, child)) => {
                    let already = self.mark(&mut seen, i, child);
                    if self.first_wins && already {
                        // Under the uniqueness promise, the first value already stands.
                        self.skip(parser, depth + 1)?;
                    } else {
                        if already {
                            // Invalidate only branches that supplied results,
                            // not every descendant the plan could have selected.
                            self.clear(child);
                        } else {
                            found += 1;
                        }
                        self.value(parser, strbuf, child, depth + 1)?;
                    }
                }
                None => self.skip(parser, depth + 1)?,
            }

            // With no validation or keys left to find, skip the object remainder.
            if skip_rest && found == wanted {
                return parser.skip_container(b'{', b'}');
            }

            // Compact JSON puts the next key right after the comma.
            if let Some(&[b',', b'"']) = parser.read.peek_n(2) {
                parser.read.eat(2);
                continue;
            }
            match parser.skip_space() {
                Some(b',') => match parser.skip_space() {
                    Some(b'"') => continue,
                    _ => return Err(parser.error(ErrorCode::ExpectObjectKeyOrEnd)),
                },
                Some(b'}') => return Ok(()),
                Some(_) => return Err(parser.error(ErrorCode::ExpectedObjectCommaOrEnd)),
                None => return Err(parser.error(ErrorCode::EofWhileParsing)),
            }
        }
    }

    fn array<R: Reader<'de>>(
        &mut self,
        parser: &mut Parser<R>,
        strbuf: &mut Vec<u8>,
        node: u32,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_PARSE_DEPTH {
            return Err(parser.error(ErrorCode::RecursionLimitExceeded));
        }
        parser.read.eat(1);
        if let Some(b']') = parser.skip_space_peek() {
            parser.read.eat(1);
            return Ok(());
        }

        let plan_node = &self.plan.nodes[node as usize];
        let mut indices = plan_node.indices.iter().peekable();
        let mut left = plan_node.indices.len();
        let mut at = 0usize;
        loop {
            let child = if plan_node.indices_sorted {
                if indices.peek().is_some_and(|&&(idx, _)| idx == at) {
                    indices.next().map(|&(_, child)| child)
                } else {
                    None
                }
            } else if let Some(index) = &plan_node.array_index {
                index.get(&at).copied()
            } else {
                // Unfinished narrow plans retain the bounded scan.
                plan_node
                    .indices
                    .iter()
                    .find(|&&(idx, _)| idx == at)
                    .map(|&(_, child)| child)
            };
            match child {
                Some(child) => {
                    left -= 1;
                    self.value(parser, strbuf, child, depth + 1)?
                }
                None => self.skip(parser, depth + 1)?,
            }
            at += 1;

            // No index repeats, so with no validation or indices left to find,
            // skip the array remainder. Unlike an object this needs no
            // uniqueness promise: a later element cannot replace an earlier one.
            if !self.checked && left == 0 {
                return parser.skip_container(b'[', b']');
            }

            match parser.skip_space() {
                Some(b',') => continue,
                Some(b']') => return Ok(()),
                Some(_) => return Err(parser.error(ErrorCode::ExpectedArrayCommaOrEnd)),
                None => return Err(parser.error(ErrorCode::EofWhileParsing)),
            }
        }
    }

    /// Links a result's ancestors once, stopping at a branch already represented.
    fn activate(&mut self, mut node: u32) {
        while node != 0 && self.live[node as usize].next == UNLINKED {
            let parent = self.plan.nodes[node as usize].parent as usize;
            self.live[node as usize].next = self.live[parent].child;
            self.live[parent].child = node;
            node = parent as u32;
        }
    }

    /// The first repeat pays one plan scan to discover existing results. Later
    /// invalidations walk only branches populated since their ancestor last
    /// cleared, so missing descendants cannot multiply the document's work.
    fn clear(&mut self, node: u32) {
        if self.live.is_empty() {
            self.live = vec![
                Live {
                    child: 0,
                    next: UNLINKED,
                };
                self.plan.nodes.len()
            ];
            for (id, n) in self.plan.nodes.iter().enumerate() {
                if n.slot.is_some_and(|slot| self.out.is_set(slot as usize)) {
                    self.activate(id as u32);
                }
            }
        }
        self.clear_live(node);
    }

    fn clear_live(&mut self, node: u32) {
        if let Some(slot) = self.plan.nodes[node as usize].slot {
            self.out.clear(slot as usize);
        }
        let mut child = self.live[node as usize].child;
        self.live[node as usize].child = 0;
        while child != 0 {
            self.clear_live(child);
            let next = self.live[child as usize].next;
            self.live[child as usize].next = UNLINKED;
            child = next;
        }
    }

    /// Resolves descendants from an already-built value when one path prefixes another.
    fn descend_value(&mut self, value: &Value, node: u32) {
        let n = &self.plan.nodes[node as usize];
        if value.is_object() {
            for (key, child) in n.keys.iter() {
                let hit = if self.first_wins {
                    value.get(key.as_str())
                } else {
                    last_key(value, key)
                };
                if let Some(v) = hit {
                    self.fill(v, *child);
                }
            }
        } else if value.is_array() {
            for (idx, child) in n.indices.iter() {
                if let Some(v) = value.get(*idx) {
                    self.fill(v, *child);
                }
            }
        }
    }

    fn fill(&mut self, value: &Value, node: u32) {
        let n = &self.plan.nodes[node as usize];
        if let Some(slot) = n.slot {
            self.out.put(slot as usize, Extracted::Value(value.clone()));
        }
        if n.slot.is_some() && !self.live.is_empty() {
            self.activate(node);
        }
        if !n.keys.is_empty() {
            self.descend_value(value, node);
        }
    }
}

/// Last matching object value, preserving the document walk's duplicate rule.
fn last_key<'v>(value: &'v Value, key: &str) -> Option<&'v Value> {
    match value.as_pair_slice() {
        Some(pairs) => pairs
            .iter()
            .rfind(|(k, _)| k.as_node_str() == Some(key))
            .map(|(_, v)| v),
        // Hash-map-backed values cannot contain duplicate keys.
        None => value.get(key),
    }
}

/// Parses the current value in place. Scalars are built directly, unescaped
/// strings borrow the input, and only containers need an arena.
fn parse_value_in_place<'de, R: Reader<'de>>(
    parser: &mut Parser<R>,
    strbuf: &mut Vec<u8>,
    depth: usize,
) -> Result<Extracted<'de>> {
    match parser.skip_space_peek() {
        Some(b'{') | Some(b'[') => {
            let mut shared = Arc::new(Shared::default());
            let ptr = Arc::as_ptr(&shared);
            // Expose the original Arc allocation, including its header, before
            // narrowing to &mut Shared. pack_shared reconstructs that header
            // through with_exposed_provenance to increment the strong count.
            ptr.expose_provenance();
            let smut: &mut Shared = unsafe { &mut *(ptr as *mut _) };
            let mut parsed = Value::new();
            parsed.parse_without_padding(smut, strbuf, parser, depth)?;
            let _ = Arc::get_mut(&mut shared);
            Ok(Extracted::Value(parsed))
        }
        peeked => {
            let mut scalar = None;
            parse_scalar(parser, strbuf, peeked, |value| scalar = Some(value))?;
            Ok(scalar.expect("parse_scalar stores a value when it succeeds"))
        }
    }
}

/// Parses the scalar whose first byte the caller peeked and hands it to
/// `store` from the arm that parsed it, so a `store` inlined here is compiled
/// once per variant. A container's opening byte is an invalid value here.
#[inline(always)]
fn parse_scalar<'de, R: Reader<'de>>(
    parser: &mut Parser<R>,
    strbuf: &mut Vec<u8>,
    peeked: Option<u8>,
    store: impl FnOnce(Extracted<'de>),
) -> Result<()> {
    match peeked {
        Some(b'"') => {
            parser.read.eat(1);
            match parser.parse_str(strbuf)? {
                // Borrow unescaped input; copy parser scratch before it is reused.
                Reference::Borrowed(s) => store(Extracted::Str(s)),
                Reference::Copied(s) => store(Extracted::Value(Value::copy_str(s))),
            }
        }
        Some(c @ b'-') | Some(c @ b'0'..=b'9') => {
            let start = parser.read.index();
            parser.read.eat(1);
            match parser.parse_number(c) {
                Ok(ParserNumber::Unsigned(u)) => store(Extracted::U64(u)),
                Ok(ParserNumber::Signed(i)) => store(Extracted::I64(i)),
                Ok(ParserNumber::Float(f)) => {
                    let token = parser.read.slice_unchecked(start, parser.read.index());
                    if is_integer_token(token) {
                        // SAFETY: a number token is ASCII.
                        store(Extracted::BigInt(unsafe { std::str::from_utf8_unchecked(token) }))
                    } else if f.is_finite() {
                        // Preserve negative zero across every decode path.
                        store(Extracted::F64(restore_neg_zero(f, token)))
                    } else {
                        return Err(parser.error(ErrorCode::InvalidNumber));
                    }
                }
                Err(err) => store(Extracted::BigInt(parser.huge_int(start, c, err)?)),
            }
        }
        Some(_) => {
            let (slice, _) = parser.skip_one(true)?;
            match slice {
                b"true" => store(Extracted::Bool(true)),
                b"false" => store(Extracted::Bool(false)),
                b"null" => store(Extracted::Null),
                _ => return Err(parser.error(ErrorCode::InvalidJsonValue)),
            }
        }
        None => return Err(parser.error(ErrorCode::EofWhileParsing)),
    }
    Ok(())
}
