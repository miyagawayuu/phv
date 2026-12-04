//! Compiles typed HIR into register bytecode.
//!
//! Locals live in fixed registers (captures, then parameters, then the rest);
//! temporaries are allocated above them like a stack.

use phv_syntax::{Diagnostic, SourceMap};
use phv_types::hir::*;
use phv_types::types::Type;
use phv_vm::bytecode::*;
use std::collections::HashMap;

/// Fails only for a function too large for the register file (each frame has
/// at most `NO_REG` registers).
pub fn compile(h: &HProgram, sources: &SourceMap) -> Result<Program, Diagnostic> {
    compile_with(h, sources, Options::default())
}

/// What a program is compiled for besides running.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// An `Instr::Cover` before each statement (`phv test --coverage`, `phv dap`),
    /// and the variables cleared when a function starts (so the debugger never
    /// shows a value left by an earlier call).
    pub statement_markers: bool,
    /// An `Instr::Enter` at the start of each function (`phv run --profile`).
    pub call_counts: bool,
}

/// `compile` with `opts`.
pub fn compile_with(h: &HProgram, sources: &SourceMap, opts: Options) -> Result<Program, Diagnostic> {
    FOLDED_LEFT.with(|left| left.set(FOLDED_MAX));
    let mut pc = ProgCtx {
        coverage: opts.statement_markers,
        call_counts: opts.call_counts,
        consts: Vec::new(),
        str_consts: HashMap::new(),
        shared_strs: HashMap::new(),
        builtins: Vec::new(),
        builtin_ids: HashMap::new(),
        methods: Vec::new(),
        method_ids: HashMap::new(),
        gen_class: h.exc_classes.get("Generator").copied(),
    };
    let funcs = h.funcs.iter().map(|f| FnC::compile(&mut pc, f)).collect::<Result<Vec<_>, _>>()?;
    for c in &h.classes {
        for (name, _) in &c.by_name {
            pc.method(name);
        }
    }
    let classes = h
        .classes
        .iter()
        .map(|c| Class {
            name: c.name.clone(),
            parent: c.parent,
            fields: c
                .fields
                .iter()
                .map(|f| Field {
                    name: f.name.clone(),
                    default: to_const(&f.default),
                    public: f.public,
                    kind: native_kind(&f.ty),
                })
                .collect(),
            vtable: c.vtable.clone(),
            supers: c.supers.clone(),
            by_name: {
                let mut by_name: Vec<(u32, u32)> = c.by_name.iter().map(|(n, f)| (pc.method_ids[n], *f)).collect();
                by_name.sort_unstable();
                by_name.dedup_by_key(|(n, _)| *n);
                by_name
            },
            cases: c.cases.iter().map(|(n, v)| (n.clone(), to_const(v))).collect(),
            acyclic: c.acyclic,
        })
        .collect();
    let files = sources
        .files
        .iter()
        .map(|f| FileInfo { name: f.name.clone(), line_starts: f.line_starts().to_vec() })
        .collect();
    Ok(Program {
        funcs,
        classes,
        consts: pc.consts,
        main: h.main,
        builtin_names: pc.builtins,
        method_names: pc.methods,
        files,
        exc_classes: h.exc_classes.clone(),
        ..Default::default()
    })
}

fn too_large(f: &HFunc, too_long: bool) -> Diagnostic {
    let what = match f.kind {
        FuncKind::Main => "this script".to_string(),
        FuncKind::Template => "this template".to_string(),
        FuncKind::Closure => "this closure".to_string(),
        _ => format!("`{}`", f.name),
    };
    let why = if too_long {
        format!("its code would be more than {MAX_CODE} instructions")
    } else {
        format!("it needs more than {} registers for its variables and temporary values", NO_REG - 1)
    };
    Diagnostic::error(format!("{what} is too large to compile"), f.span)
        .note(why)
        .note("split it into smaller functions")
}

fn to_const(c: &HConst) -> Const {
    match c {
        HConst::Null => Const::Null,
        HConst::Bool(b) => Const::Bool(*b),
        HConst::Int(i) => Const::Int(*i),
        HConst::Float(f) => Const::Float(*f),
        HConst::Str(s) => Const::Str(s.to_string()),
        HConst::EmptyList => Const::EmptyList,
        HConst::EmptyMap => Const::EmptyMap,
        HConst::EmptySet => Const::EmptySet,
    }
}

struct ProgCtx {
    coverage: bool,
    call_counts: bool,
    consts: Vec<Const>,
    str_consts: HashMap<String, u32>,
    /// The pool index of each shared string of the program (by address and
    /// length), so a long constant used many times is hashed once, not at each
    /// use (found by the 1.2.0 audit: 100,000 uses of a 1 MiB constant took 21 s).
    /// The program, which holds the strings, outlives this. Only strings longer
    /// than `FOLD_STR_MAX` are looked up here: folding and literal merging make
    /// short-lived strings, never longer than that, and a freed address reused
    /// by another string of the same length would find the wrong constant
    /// (22nd assessment, C-2).
    shared_strs: HashMap<(usize, usize), u32>,
    builtins: Vec<String>,
    builtin_ids: HashMap<String, u32>,
    methods: Vec<String>,
    method_ids: HashMap<String, u32>,
    /// The class of generators (`Generator` in the prelude).
    gen_class: Option<u32>,
}

impl ProgCtx {
    fn str_const(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.str_consts.get(s) {
            return i;
        }
        let i = self.consts.len() as u32;
        self.consts.push(Const::Str(s.to_string()));
        self.str_consts.insert(s.to_string(), i);
        i
    }

    fn shared_str_const(&mut self, s: &std::rc::Rc<str>) -> u32 {
        if s.len() <= FOLD_STR_MAX {
            return self.str_const(s);
        }
        let key = (s.as_ptr() as usize, s.len());
        if let Some(&i) = self.shared_strs.get(&key) {
            return i;
        }
        let i = self.str_const(s);
        self.shared_strs.insert(key, i);
        i
    }

    fn constant(&mut self, c: Const) -> u32 {
        if let Const::Str(s) = &c {
            return self.str_const(s);
        }
        self.consts.push(c);
        self.consts.len() as u32 - 1
    }

    fn method(&mut self, name: &str) -> u32 {
        if let Some(&i) = self.method_ids.get(name) {
            return i;
        }
        let i = self.methods.len() as u32;
        self.methods.push(name.to_string());
        self.method_ids.insert(name.to_string(), i);
        i
    }

    fn builtin(&mut self, name: &str) -> u32 {
        if let Some(&i) = self.builtin_ids.get(name) {
            return i;
        }
        let i = self.builtins.len() as u32;
        self.builtins.push(name.to_string());
        self.builtin_ids.insert(name.to_string(), i);
        i
    }
}

struct LoopCtx {
    breaks: Vec<usize>,
    continues: Vec<usize>,
    /// `tries.len()` when the loop started.
    tries: usize,
    /// The register holding the collection a `foreach` walks: cleared when
    /// the loop is left, so it does not keep the collection alive (or shared,
    /// which would make the next change of it copy it whole).
    iter: Option<Reg>,
    /// `break N` and `continue N` (N > 1) from loops inside this one: they go
    /// through code emitted once at its end, which clears the collections of
    /// the loops they leave (`left_iters`). Clearing them at each jump made
    /// the code grow with the number of jumps times the depth of the loops.
    far_breaks: Vec<usize>,
    far_continues: Vec<usize>,
    left_iters: Vec<Reg>,
    /// The loops outside this one (by index) that such jumps from it or from
    /// inside it go to.
    left_to: Vec<usize>,
}

impl LoopCtx {
    fn new(tries: usize, iter: Option<Reg>) -> LoopCtx {
        LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
            tries,
            iter,
            far_breaks: Vec::new(),
            far_continues: Vec::new(),
            left_iters: Vec::new(),
            left_to: Vec::new(),
        }
    }
}

/// An enclosing `try` statement while its body or catches are compiled.
struct TryCtx {
    /// Exception handlers of this statement that are currently installed.
    active: u32,
    finally: Option<FinallyCtx>,
}

/// The `finally` block of an enclosing `try`. Its code is emitted once: every
/// way into it sets `why` (0: the end of the body or a catch, 1: an exception,
/// 2 and up: an entry of `exits`), and the code after the block continues
/// from there. Inlining the block at each `return`, `break` and `continue`
/// instead made nested `finally` blocks grow exponentially.
struct FinallyCtx {
    why: Reg,
    /// The exception (`why` 1) or the value returned (`Exit::Ret`).
    val: Reg,
    /// Jumps to the start of the block, patched when it is emitted.
    entries: Vec<usize>,
    /// The ways out of the statement that pass through the block.
    exits: Vec<Exit>,
}

/// A jump out of `try` statements, continued after each `finally` block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// `return` with the value in a register.
    Ret,
    RetNull,
    /// `break` and `continue`, by index in `loops`; true when they leave
    /// loops inside that one (`LoopCtx::far_breaks`).
    Break(usize, bool),
    Continue(usize, bool),
}

/// Instructions one function may have. Code grows in proportion to the
/// source, so this is far above what a function of `MAX_TOKENS` tokens needs.
const MAX_CODE: usize = 1 << 23;

struct FnC<'a> {
    pc: &'a mut ProgCtx,
    code: Vec<Instr>,
    offsets: Vec<u32>,
    reg_of: Vec<Reg>,
    /// Per local: declared `string` (its register never holds anything but
    /// a plain string once it is assigned).
    str_local: Vec<bool>,
    num_locals: u16,
    next: u16,
    /// Temporaries that hold a string, a collection, an object or a closure
    /// their instruction only read: emptied when they are given back (see
    /// `release`).
    owed: Vec<Reg>,
    /// Temporaries given back while they held a value (`release`): each is
    /// emptied before the next instruction, unless that instruction writes
    /// the register anyway (see `emit`).
    pending: Vec<Reg>,
    /// Compare-and-jumps on temporaries that still held a value, with those
    /// temporaries: they are emptied where the jump goes too (see `patch`).
    at_jump: Vec<(usize, Vec<Reg>)>,
    /// The start of the loop whose condition is being compiled at its end:
    /// where its jumps will go (they are emitted before they are pointed).
    back_to: Option<u32>,
    /// Temporaries left for a loop's next pass to write, by a jump of the
    /// condition at its end: owed again once the loop is left.
    kept_back: Vec<Reg>,
    /// The furthest position a jump was pointed to.
    joined: u32,
    max: u16,
    loops: Vec<LoopCtx>,
    tries: Vec<TryCtx>,
    off: u32,
    /// Set when a register beyond the register file was asked for; the code is then discarded.
    too_big: bool,
    /// Set (with `too_big`) when the code went past `MAX_CODE` instructions.
    too_long: bool,
    /// The function's source file (statements from other files are not covered).
    file: u32,
    /// Inside statements that refuse output from the functions they call.
    guarded: bool,
}

impl<'a> FnC<'a> {
    fn compile(pc: &'a mut ProgCtx, f: &HFunc) -> Result<Function, Diagnostic> {
        if f.locals.len() >= NO_REG as usize {
            return Err(too_large(f, false));
        }
        // Register layout: captures, params, then the remaining locals.
        let mut reg_of = vec![Reg::MAX; f.locals.len()];
        let mut next: u16 = 0;
        for id in f.captures.iter().chain(f.params.iter()) {
            reg_of[*id as usize] = next;
            next += 1;
        }
        for r in reg_of.iter_mut() {
            if *r == Reg::MAX {
                *r = next;
                next += 1;
            }
        }
        let mut c = FnC {
            pc,
            code: Vec::new(),
            offsets: Vec::new(),
            reg_of,
            str_local: f.locals.iter().map(|l| l.ty == Type::Str).collect(),
            num_locals: next,
            next,
            owed: Vec::new(),
            pending: Vec::new(),
            at_jump: Vec::new(),
            back_to: None,
            kept_back: Vec::new(),
            joined: 0,
            max: next,
            loops: Vec::new(),
            tries: Vec::new(),
            off: f.span.start,
            too_big: false,
            too_long: false,
            file: f.span.file,
            guarded: false,
        };
        if c.pc.call_counts {
            c.emit(Instr::Enter);
        }
        if c.pc.coverage {
            // Registers keep what earlier calls left in them; the debugger must not show that.
            let given: Vec<u32> = f.captures.iter().chain(f.params.iter()).copied().collect();
            for id in 0..f.locals.len() {
                if !given.contains(&(id as u32)) {
                    let r = c.reg_of[id];
                    c.emit(Instr::Null(r));
                }
            }
        }
        let generator = has_yield(&f.body);
        if generator {
            // The call makes the generator; the body runs when a loop asks.
            let n = c.num_params(f);
            c.emit(Instr::GenStart(n));
        }
        match f.kind {
            FuncKind::Template => {
                c.emit(Instr::PushOut);
                c.block(&f.body);
                let r = c.alloc();
                c.emit(Instr::PopOutHtml(r));
                c.emit(Instr::Ret(r));
            }
            _ => {
                c.block(&f.body);
                c.emit(Instr::RetNull);
            }
        }
        if c.too_big {
            return Err(too_large(f, c.too_long));
        }
        // Variables as the source names them (temporaries have other names).
        let locals = f
            .locals
            .iter()
            .zip(&c.reg_of)
            .filter(|(l, _)| l.name.chars().next().is_some_and(|ch| ch.is_alphabetic() || ch == '_'))
            .filter(|(l, _)| l.name.chars().all(|ch| ch.is_alphanumeric() || ch == '_'))
            .map(|(l, r)| (l.name.clone(), *r, l.ty.is_nullable() || l.ty == phv_types::types::Type::Any))
            .collect();
        Ok(Function {
            locals,
            native: if generator { None } else { native_sig(f) },
            name: f.name.clone(),
            file: f.file,
            num_params: (f.captures.len() + f.params.len()) as u16,
            num_regs: c.max,
            code: c.code,
            offsets: c.offsets,
        })
    }

    // ----- helpers -------------------------------------------------------

    /// The registers a call fills: the captures, then the parameters.
    fn num_params(&mut self, f: &HFunc) -> u16 {
        u16::try_from(f.captures.len() + f.params.len()).unwrap_or_else(|_| {
            self.too_big = true;
            0
        })
    }

    /// Whether values of type `t` are generators.
    fn is_generator(&self, t: &Type) -> bool {
        matches!(t, Type::Class(c, _) if Some(*c) == self.pc.gen_class)
    }

    /// Past `MAX_CODE` instructions the function is reported as too large;
    /// the code is not kept growing meanwhile (and is discarded).
    fn emit(&mut self, i: Instr) -> usize {
        if !self.pending.is_empty() {
            self.settle(Some(&i));
        }
        self.push(i)
    }

    fn push(&mut self, i: Instr) -> usize {
        if self.code.len() >= MAX_CODE {
            self.too_long = true;
            self.too_big = true;
            return 0;
        }
        self.code.push(i);
        self.offsets.push(self.off);
        self.code.len() - 1
    }

    /// Deals with the temporaries given back with a value still in them
    /// (`release`), before instruction `next` (or, with none, the start of
    /// a loop). Each is emptied there, unless it need not be:
    /// - `next` writes the register without reading it, and without running
    ///   anything first: the value goes then;
    /// - `next` only computes or reads (it runs no other code and changes no
    ///   string or collection in place, so that a copy left meanwhile costs
    ///   nothing): the register waits for the instruction after it, where
    ///   it may be written;
    /// - `next` jumps back to code that writes the register before anything
    ///   else could notice (the loop's next pass reads the element again);
    /// - `next` is a `return`.
    fn settle(&mut self, next: Option<&Instr>) {
        use Instr::*;
        let pending = std::mem::take(&mut self.pending);
        if matches!(next, Some(Ret(_) | RetNull)) {
            return;
        }
        // Where a jump back goes (`back_to`: not pointed yet).
        let back = |t: u32, len: usize| if t == 0 { self.back_to } else { Some(t).filter(|t| (*t as usize) < len) };
        let (target, conditional) = match next {
            Some(Jump(t)) => (back(*t, self.code.len()), false),
            Some(
                JumpIfFalse(_, t)
                | JumpIfTrue(_, t)
                | JumpIfNotLtI(_, _, t)
                | JumpIfNotLeI(_, _, t)
                | JumpIfNotLtIImm(_, _, t)
                | JumpIfNotLeIImm(_, _, t)
                | JumpIfLtIImm(_, _, t)
                | JumpIfLeIImm(_, _, t),
            ) => (back(*t, self.code.len()), true),
            _ => (None, false),
        };
        // (An exception could take the copy to a handler: nothing waits there.)
        let waits = self.tries.is_empty() && next.is_some_and(reads_only);
        let plain = self.tries.is_empty();
        for r in pending {
            if next.is_some_and(|i| overwrites(i, r, plain)) {
                continue;
            }
            // (Never past an instruction that writes the register.)
            if next.is_some_and(|i| reads_only(i) && dest(i) == Some(r)) {
                self.push(Null(r));
                continue;
            }
            match target {
                Some(t) if plain && self.overwritten_from(t, r) => {
                    // Gone on the way back; still owed where the loop ends.
                    if conditional {
                        self.pending.push(r);
                        if self.back_to.is_some() {
                            self.kept_back.push(r);
                        }
                    }
                }
                _ if waits => self.pending.push(r),
                _ => {
                    self.push(Null(r));
                }
            }
        }
    }

    /// Whether the code from `at` writes register `r` before it does
    /// anything but compute and read (see `settle`).
    fn overwritten_from(&self, at: u32, r: Reg) -> bool {
        for i in self.code.iter().skip(at as usize).take(16) {
            if overwrites(i, r, true) || reads_only(i) && dest(i) == Some(r) {
                return true;
            }
            if !reads_only(i) {
                return false;
            }
        }
        false
    }

    /// The position of the next instruction, as a place to jump to.
    fn here(&self) -> u32 {
        self.code.len() as u32
    }

    /// The position of the next instruction, as the start of a loop: the
    /// temporaries still to be emptied are, before it (not at every pass).
    fn loop_start(&mut self) -> u32 {
        if !self.pending.is_empty() {
            self.settle(None);
        }
        self.code.len() as u32
    }

    fn alloc(&mut self) -> Reg {
        self.alloc_n(1)
    }

    /// Registers below `NO_REG` only (it marks "no register"). Past that the
    /// function is reported as too large, and register 0 stands in meanwhile.
    fn alloc_n(&mut self, n: usize) -> Reg {
        let r = self.next;
        match (r as usize).checked_add(n).filter(|&end| end < NO_REG as usize) {
            Some(end) => {
                self.next = end as Reg;
                self.max = self.max.max(self.next);
                r
            }
            None => {
                self.too_big = true;
                0
            }
        }
    }

    /// A property slot as a bytecode operand. The checker limits classes to
    /// `u16::MAX` properties; a larger slot is reported, never truncated.
    fn prop_slot(&mut self, slot: u32) -> u16 {
        u16::try_from(slot).unwrap_or_else(|_| {
            self.too_big = true;
            0
        })
    }

    fn is_local(&self, r: Reg) -> bool {
        r < self.num_locals
    }

    /// Whether the value of `e`, read into a temporary, must not stay there
    /// once it is used: a string, a collection, an object or a closure that
    /// is not a constant. Left in the register until something else is
    /// written there, the copy keeps the value shared (and what an object
    /// holds, alive and shared): the next change of it (`$xs[] = ...`, `.=`)
    /// copies all of it, and whether a later instruction happens to use the
    /// register decided whether a loop took linear or quadratic time
    /// (audits 20 and 21). A constant is shared with the program anyway.
    fn owes(&self, e: &HExpr) -> bool {
        !matches!(e.kind, HExprKind::Local(_) | HExprKind::Const(_)) && reference(&e.ty)
    }

    /// Notes that temporary `r` holds the value of `e` after the
    /// instruction that reads it (see `owes`, `release`).
    fn keeps(&mut self, e: &HExpr, r: Reg) {
        if !self.is_local(r) && self.owes(e) && !self.owed.contains(&r) {
            self.owed.push(r);
        }
    }

    /// Gives the temporaries from `mark` back, emptying those that still
    /// hold a value (`keeps`): no temporary keeps a reference past the
    /// expression or statement it was made for. Instructions that move
    /// their operands out (calls, joins, list and map literals) and values
    /// read into the register their result goes to leave nothing to empty,
    /// and neither does a register the next instruction writes (`settle`).
    fn release(&mut self, mark: Reg) {
        if self.owed.iter().any(|r| *r >= mark) {
            // (Nothing runs after a `return` or a `throw` no jump goes past.)
            let ended = matches!(self.code.last(), Some(Instr::Ret(_) | Instr::RetNull | Instr::Throw(_)))
                && self.joined < self.code.len() as u32
                && self.pending.is_empty();
            let mut owed: Vec<Reg> = self.owed.iter().copied().filter(|r| *r >= mark).collect();
            self.owed.retain(|r| *r < mark);
            owed.sort_unstable();
            if !ended {
                self.pending.extend(owed);
            }
        }
        self.next = mark;
    }

    fn reg(&self, id: u32) -> Reg {
        self.reg_of[id as usize]
    }

    fn patch(&mut self, at: usize, target: u32) {
        if self.too_long {
            return;
        }
        self.joined = self.joined.max(target);
        // What a compare-and-jump left in its temporaries is emptied where
        // it goes as well (the jumps of a condition go forward, to here).
        if let Some(k) = self.at_jump.iter().position(|(j, _)| *j == at) {
            let (_, regs) = self.at_jump.swap_remove(k);
            if target as usize == self.code.len() {
                for r in regs {
                    if !self.pending.contains(&r) {
                        self.pending.push(r);
                    }
                }
            }
        }
        match &mut self.code[at] {
            Instr::Jump(t)
            | Instr::JumpIfFalse(_, t)
            | Instr::JumpIfTrue(_, t)
            | Instr::JumpIfNull(_, t)
            | Instr::JumpIfNotNull(_, t)
            | Instr::JumpIfNotLtI(_, _, t)
            | Instr::JumpIfNotLeI(_, _, t)
            | Instr::JumpIfNotLtIImm(_, _, t)
            | Instr::JumpIfNotLeIImm(_, _, t)
            | Instr::JumpIfLtIImm(_, _, t)
            | Instr::JumpIfLeIImm(_, _, t)
            | Instr::JumpIfEq(_, _, t)
            | Instr::JumpIfNotEq(_, _, t) => *t = target,
            Instr::IterNext { end, .. } | Instr::GenNext { end, .. } => *end = target,
            Instr::Yield { resume, .. } => *resume = target,
            Instr::TryBegin { catch, .. } => *catch = target,
            other => panic!("cannot patch {other:?}"),
        }
    }

    fn patch_all(&mut self, list: Vec<usize>, target: u32) {
        for at in list {
            self.patch(at, target);
        }
    }

    fn load_const(&mut self, dst: Reg, c: &HConst) {
        match c {
            HConst::Null => self.emit(Instr::Null(dst)),
            HConst::Bool(b) => self.emit(Instr::Bool(dst, *b)),
            HConst::Int(i) => self.emit(Instr::Int(dst, *i)),
            // Looked up in the pool without copying the text first.
            HConst::Str(s) => {
                let idx = self.pc.shared_str_const(s);
                self.emit(Instr::Const(dst, idx))
            }
            other => {
                let idx = self.pc.constant(to_const(other));
                self.emit(Instr::Const(dst, idx))
            }
        };
    }

    /// Returns a register holding `e`: the local itself for variables,
    /// otherwise a fresh temporary.
    /// For `$s = $s . a . b;` (and `$s = "{$s}...";`) on the local `id`,
    /// declared `string`: what is appended to it (`a`, `b`). A string that
    /// is safe HTML is not joined this way.
    fn self_append<'e>(&self, id: u32, value: &'e HExpr) -> Option<&'e [HExpr]> {
        let HExprKind::Concat(items, false) = &value.kind else { return None };
        let (first, rest) = items.split_first()?;
        let own = matches!(first.kind, HExprKind::Local(l) if l == id) && first.ty == Type::Str;
        let plain = self.str_local.get(id as usize).copied().unwrap_or(false) && value.ty == Type::Str;
        (own && plain && !rest.is_empty()).then_some(rest)
    }

    fn operand(&mut self, e: &HExpr) -> Reg {
        if let HExprKind::Local(id) = e.kind {
            return self.reg(id);
        }
        let t = self.alloc();
        self.expr_into(e, t);
        self.keeps(e, t);
        t
    }

    /// Like `operand`, but an int is converted to a float.
    fn float_operand(&mut self, e: &HExpr) -> Reg {
        let r = self.operand(e);
        if e.ty != Type::Int {
            return r;
        }
        let t = self.alloc();
        self.emit(Instr::IntToFloat(t, r));
        t
    }

    fn args(&mut self, args: &[HExpr]) -> Reg {
        let start = self.alloc_n(args.len());
        if self.too_big {
            return start;
        }
        for (i, a) in args.iter().enumerate() {
            self.expr_into(a, start + i as u16);
        }
        start
    }

    // ----- expressions ---------------------------------------------------

    fn expr_into(&mut self, e: &HExpr, dst: Reg) {
        if self.too_big {
            return;
        }
        let mark = self.next;
        // Expressions that write `dst` before they are done reading their
        // operands go through a temporary when `dst` is a variable.
        let multi = matches!(
            e.kind,
            HExprKind::And(..)
                | HExprKind::Or(..)
                | HExprKind::Coalesce(..)
                | HExprKind::Ternary(..)
                | HExprKind::NullSafe { .. }
                | HExprKind::Match { .. }
                | HExprKind::New(..)
        );
        let t = if multi && self.is_local(dst) { self.alloc() } else { dst };
        self.expr_raw(e, t);
        self.off = e.span.start;
        if t != dst {
            self.emit(Instr::Move(dst, t));
            self.keeps(e, t);
        }
        self.release(mark);
    }

    fn expr_raw(&mut self, e: &HExpr, dst: Reg) {
        let off = e.span.start;
        if !matches!(e.kind, HExprKind::Const(_)) {
            if let Some(c) = fold(e) {
                self.off = off;
                self.load_const(dst, &c);
                return;
            }
        }
        match &e.kind {
            HExprKind::Const(c) => {
                self.off = off;
                self.load_const(dst, c);
            }
            HExprKind::Local(id) => {
                let r = self.reg(*id);
                if r != dst {
                    self.off = off;
                    self.emit(Instr::Move(dst, r));
                }
            }
            HExprKind::Unary(k, x) => {
                let r = self.operand(x);
                self.off = off;
                self.emit(match k {
                    UnKind::NegI => Instr::NegI(dst, r),
                    UnKind::NegF => Instr::NegF(dst, r),
                    UnKind::Not => Instr::Not(dst, r),
                    UnKind::BitNot => Instr::BitNot(dst, r),
                });
            }
            HExprKind::Binary(k @ (BinKind::AddI | BinKind::SubI), a, b, false) if small_int(b).is_some() => {
                let ra = self.operand(a);
                let n = small_int(b).unwrap();
                self.off = off;
                self.emit(if *k == BinKind::AddI { Instr::AddIImm(dst, ra, n) } else { Instr::SubIImm(dst, ra, n) });
            }
            HExprKind::Binary(k, a, b, swap) if float_pair(*k, a, b) => {
                let ra = self.float_operand(a);
                let rb = self.float_operand(b);
                let (x, y) = if *swap { (rb, ra) } else { (ra, rb) };
                self.off = off;
                self.emit(float_cmp(*k, dst, x, y));
            }
            HExprKind::Binary(k, a, b, swap) => {
                // A string, collection or object to be compared must not
                // stay in a temporary (see `owes`): one is read into `dst`
                // when that is a temporary, where the result replaces it at
                // no cost; another is emptied after the comparison.
                let in_dst = !self.is_local(dst);
                let ra = if in_dst && self.owes(a) {
                    self.expr_into(a, dst);
                    dst
                } else {
                    self.operand(a)
                };
                let rb = if in_dst && ra != dst && self.owes(b) {
                    self.expr_into(b, dst);
                    dst
                } else {
                    self.operand(b)
                };
                let (x, y) = if *swap { (rb, ra) } else { (ra, rb) };
                self.off = off;
                self.emit(bin_instr(*k, dst, x, y));
            }
            HExprKind::And(a, b) | HExprKind::Or(a, b) => {
                let is_and = matches!(e.kind, HExprKind::And(..));
                self.expr_into(a, dst);
                let j =
                    if is_and { self.emit(Instr::JumpIfFalse(dst, 0)) } else { self.emit(Instr::JumpIfTrue(dst, 0)) };
                self.expr_into(b, dst);
                let end = self.here();
                self.patch(j, end);
            }
            HExprKind::Coalesce(a, b) => {
                self.expr_into(a, dst);
                let j = self.emit(Instr::JumpIfNotNull(dst, 0));
                self.expr_into(b, dst);
                let end = self.here();
                self.patch(j, end);
            }
            HExprKind::Ternary(c, t, f) => {
                let falses = self.cond_false(c);
                self.expr_into(t, dst);
                let j = self.emit(Instr::Jump(0));
                let else_at = self.here();
                self.patch_all(falses, else_at);
                self.expr_into(f, dst);
                let end = self.here();
                self.patch(j, end);
            }
            HExprKind::Concat(items, html) => {
                let merged;
                let items = match (*html, merge_literals(items)) {
                    (false, Some(m)) => {
                        merged = m;
                        &merged
                    }
                    _ => items,
                };
                let start = self.args(items);
                self.off = off;
                self.emit(Instr::Concat(dst, start, items.len() as u16, *html));
            }
            HExprKind::IntToFloat(x) | HExprKind::FloatToInt(x) | HExprKind::ToStr(x) => {
                // (`(string) escape($s)`: read where the string goes.)
                let r = if !self.is_local(dst) && self.owes(x) {
                    self.expr_into(x, dst);
                    dst
                } else {
                    self.operand(x)
                };
                self.off = off;
                self.emit(match e.kind {
                    HExprKind::IntToFloat(_) => Instr::IntToFloat(dst, r),
                    HExprKind::FloatToInt(_) => Instr::FloatToInt(dst, r),
                    _ => Instr::ToStr(dst, r),
                });
            }
            HExprKind::List(items) => {
                let start = self.args(items);
                self.off = off;
                self.emit(Instr::NewList(dst, start, items.len() as u16));
            }
            HExprKind::Map(pairs) => {
                let start = self.alloc_n(pairs.len() * 2);
                if self.too_big {
                    return;
                }
                for (i, (k, v)) in pairs.iter().enumerate() {
                    self.expr_into(k, start + 2 * i as u16);
                    self.expr_into(v, start + 2 * i as u16 + 1);
                }
                self.off = off;
                self.emit(Instr::NewMap(dst, start, pairs.len() as u16));
            }
            HExprKind::Range(a, b, incl) => {
                let ra = self.operand(a);
                let rb = self.operand(b);
                self.off = off;
                self.emit(Instr::Range(dst, ra, rb, *incl));
            }
            HExprKind::Index(b, k) | HExprKind::IndexOrNull(b, k) => {
                // A container that is not a variable (`$o->xs` of `$o->xs[0]`,
                // the row of `$grid[$i][$j]`) must not stay in a temporary
                // once the element is read: left there it kept the property
                // or the row shared until the register was used again, so the
                // next change of it (`$o->xs[] = ...`) copied all of it, and a
                // loop reading an element and then growing the collection
                // took quadratic time (audit 21). It is read into `dst` when
                // that is a temporary (the element then replaces it, at no
                // cost), and emptied after the read otherwise (`owes`).
                let temporary = !matches!(b.kind, HExprKind::Local(_));
                // (A number read into a variable goes through a temporary
                // the same way, then to the variable: native code reads
                // `GetProp(t, ..); Index(t, t, k)` without copying the
                // collection at all.)
                let number = matches!(e.ty, Type::Int | Type::Float | Type::Bool);
                let to = if temporary && number && self.is_local(dst) { self.alloc() } else { dst };
                let rb = if temporary && !self.is_local(to) {
                    self.expr_into(b, to);
                    to
                } else {
                    self.operand(b)
                };
                let rk = self.operand(k);
                self.off = off;
                if matches!(e.kind, HExprKind::Index(..)) {
                    self.emit(Instr::Index(to, rb, rk));
                } else {
                    self.emit(Instr::IndexOrNull(to, rb, rk));
                }
                if to != dst {
                    self.emit(Instr::Move(dst, to));
                }
            }
            HExprKind::Prop(o, slot) => {
                // An object that is not a variable (`view($rows)->title`,
                // `$a->b->c`) is read into `dst` when that is a temporary:
                // the property then replaces it (see `owes`).
                let ro = if !self.is_local(dst) && self.owes(o) {
                    self.expr_into(o, dst);
                    dst
                } else {
                    self.operand(o)
                };
                self.off = off;
                let slot = self.prop_slot(*slot);
                self.emit(Instr::GetProp(dst, ro, slot));
            }
            HExprKind::NullSafe { tmp, obj, body } => {
                let t = self.reg(*tmp);
                self.expr_into(obj, t);
                let j = self.emit(Instr::JumpIfNull(t, 0));
                self.expr_into(body, dst);
                // The object is kept in a hidden variable: let go once the
                // member is read (see `owes`).
                self.emit(Instr::Null(t));
                let j_end = self.emit(Instr::Jump(0));
                let null_at = self.here();
                self.patch(j, null_at);
                self.emit(Instr::Null(dst));
                let end = self.here();
                self.patch(j_end, end);
            }
            HExprKind::Call(fid, args) => {
                let start = self.args(args);
                self.off = off;
                self.emit(Instr::Call { dst, func: *fid, args: start, argc: args.len() as u16 });
            }
            HExprKind::CallVirtual(slot, args) => {
                let start = self.args(args);
                self.off = off;
                self.emit(Instr::CallVirtual { dst, slot: *slot, args: start, argc: args.len() as u16 });
            }
            HExprKind::CallBuiltin(name, args) => {
                let start = self.args(args);
                let id = self.pc.builtin(name);
                self.off = off;
                self.emit(Instr::CallBuiltin { dst, id, args: start, argc: args.len() as u16 });
            }
            HExprKind::CallNamed(name, args) => {
                let start = self.args(args);
                let id = self.pc.method(name);
                self.off = off;
                self.emit(Instr::CallNamed { dst, name: id, args: start, argc: args.len() as u16 });
            }
            HExprKind::EnumCase(class, idx) => {
                self.off = off;
                self.emit(Instr::EnumCase(dst, *class, *idx));
            }
            HExprKind::EnumCases(class) => {
                self.off = off;
                self.emit(Instr::EnumCases(dst, *class));
            }
            HExprKind::EnumFrom(class, v, try_) => {
                let r = self.operand(v);
                self.off = off;
                self.emit(Instr::EnumFrom { dst, class: *class, val: r, try_: *try_ });
            }
            HExprKind::CallClosure(callee, args) => {
                let rc = self.operand(callee);
                let start = self.args(args);
                self.off = off;
                self.emit(Instr::CallClosure { dst, callee: rc, args: start, argc: args.len() as u16 });
            }
            HExprKind::New(cid, ctor, args) => {
                self.off = off;
                self.emit(Instr::NewObject(dst, *cid));
                if let Some(ctor) = ctor {
                    let start = self.alloc_n(args.len() + 1);
                    if self.too_big {
                        return;
                    }
                    self.emit(Instr::Move(start, dst));
                    for (i, a) in args.iter().enumerate() {
                        self.expr_into(a, start + 1 + i as u16);
                    }
                    let scratch = self.alloc();
                    self.off = off;
                    self.emit(Instr::Call { dst: scratch, func: *ctor, args: start, argc: args.len() as u16 + 1 });
                }
            }
            HExprKind::Closure(fid, caps) => {
                let start = self.args(caps);
                self.off = off;
                self.emit(Instr::MakeClosure { dst, func: *fid, caps: start, n: caps.len() as u16 });
                // The closure holds its own copies. The ones staged for it
                // are let go: left in their temporaries they kept a captured
                // list, map or string shared after the closure was gone, so
                // the next change of the variable copied all of it (audit
                // 21: `$xs[] = $i; f(fn() => count($xs));` in a loop took
                // quadratic time). Numbers share nothing.
                for (i, c) in caps.iter().enumerate() {
                    if !matches!(c.ty, Type::Int | Type::Float | Type::Bool | Type::Null) {
                        self.emit(Instr::Null(start + i as u16));
                    }
                }
            }
            HExprKind::Match { subject, arms, default } => {
                let s = subject.as_ref().map(|s| {
                    let t = self.alloc();
                    self.expr_into(s, t);
                    (t, s.ty.clone())
                });
                // The subject is let go where the comparisons end (`owes`).
                let subject_owed = match (&s, subject) {
                    (Some((t, _)), Some(e)) if self.owes(e) => Some(*t),
                    _ => None,
                };
                let mut arm_jumps: Vec<Vec<usize>> = Vec::new();
                for (conds, _) in arms {
                    let mut jumps = Vec::new();
                    for c in conds {
                        let mark = self.next;
                        match &s {
                            Some((sr, sty)) => {
                                let rc = self.operand(c);
                                if let (Type::Float, Type::Float) = (sty, &c.ty) {
                                    let t = self.alloc();
                                    self.emit(Instr::EqF(t, *sr, rc));
                                    jumps.push(self.emit(Instr::JumpIfTrue(t, 0)));
                                } else if self.owes(c) {
                                    // Compared first, so that the value can
                                    // be let go before the jump.
                                    let t = self.alloc();
                                    self.emit(Instr::Eq(t, *sr, rc));
                                    self.owed.retain(|r| *r != rc);
                                    self.emit(Instr::Null(rc));
                                    jumps.push(self.emit(Instr::JumpIfTrue(t, 0)));
                                } else {
                                    // `EqI` and `Eq` agree on ints.
                                    jumps.push(self.emit(Instr::JumpIfEq(*sr, rc, 0)));
                                }
                            }
                            None => {
                                let rc = self.operand(c);
                                jumps.push(self.emit(Instr::JumpIfTrue(rc, 0)));
                            }
                        }
                        self.release(mark);
                    }
                    arm_jumps.push(jumps);
                }
                let mut ends = Vec::new();
                match default {
                    Some(d) => {
                        if let Some(t) = subject_owed {
                            self.emit(Instr::Null(t));
                        }
                        self.expr_into(d, dst);
                        ends.push(self.emit(Instr::Jump(0)));
                    }
                    None => {
                        let r = match &s {
                            Some((sr, _)) => *sr,
                            None => {
                                let t = self.alloc();
                                self.emit(Instr::Bool(t, true));
                                t
                            }
                        };
                        self.off = off;
                        self.emit(Instr::MatchError(r));
                    }
                }
                for ((_, body), jumps) in arms.iter().zip(arm_jumps) {
                    let at = self.here();
                    self.patch_all(jumps, at);
                    if let Some(t) = subject_owed {
                        self.emit(Instr::Null(t));
                    }
                    self.expr_into(body, dst);
                    ends.push(self.emit(Instr::Jump(0)));
                }
                let end = self.here();
                self.patch_all(ends, end);
            }
            HExprKind::Is(x, test) => {
                let r = self.operand(x);
                self.off = off;
                self.emit(match test {
                    TestKind::Class(c) => Instr::InstanceOf(dst, r, *c),
                    TestKind::Null => Instr::IsType(dst, r, TypeTag::Null),
                    TestKind::Bool => Instr::IsType(dst, r, TypeTag::Bool),
                    TestKind::Int => Instr::IsType(dst, r, TypeTag::Int),
                    TestKind::Float => Instr::IsType(dst, r, TypeTag::Float),
                    TestKind::Str => Instr::IsType(dst, r, TypeTag::Str),
                    TestKind::Html => Instr::IsType(dst, r, TypeTag::Html),
                    TestKind::List => Instr::IsType(dst, r, TypeTag::List),
                    TestKind::Map => Instr::IsType(dst, r, TypeTag::Map),
                    TestKind::Set => Instr::IsType(dst, r, TypeTag::Set),
                    TestKind::Func => Instr::IsType(dst, r, TypeTag::Closure),
                });
            }
            HExprKind::Throw(x) => {
                let r = self.operand(x);
                self.off = off;
                self.emit(Instr::Throw(r));
            }
        }
    }

    /// Emits code that jumps when `e` is false; returns the jumps to patch.
    fn cond_false(&mut self, e: &HExpr) -> Vec<usize> {
        let mark = self.next;
        let out = match &e.kind {
            HExprKind::And(a, b) => {
                let mut f = self.cond_false(a);
                f.extend(self.cond_false(b));
                f
            }
            HExprKind::Or(a, b) => {
                let t = self.cond_true(a);
                let f = self.cond_false(b);
                let at = self.here();
                self.patch_all(t, at);
                f
            }
            HExprKind::Unary(UnKind::Not, x) => self.cond_true(x),
            HExprKind::Const(HConst::Bool(true)) => Vec::new(),
            HExprKind::Binary(k @ (BinKind::LtI | BinKind::LeI), a, b, false) if small_int(b).is_some() => {
                let ra = self.operand(a);
                let n = small_int(b).unwrap();
                self.off = e.span.start;
                let i = if *k == BinKind::LtI {
                    Instr::JumpIfNotLtIImm(ra, n, 0)
                } else {
                    Instr::JumpIfNotLeIImm(ra, n, 0)
                };
                vec![self.emit(i)]
            }
            HExprKind::Binary(k @ (BinKind::LtI | BinKind::LeI), a, b, swap) => {
                let ra = self.operand(a);
                let rb = self.operand(b);
                let (x, y) = if *swap { (rb, ra) } else { (ra, rb) };
                self.off = e.span.start;
                let i = if *k == BinKind::LtI { Instr::JumpIfNotLtI(x, y, 0) } else { Instr::JumpIfNotLeI(x, y, 0) };
                vec![self.emit(i)]
            }
            // A string, collection or object that is not a variable, left
            // in a temporary by the compare-and-jump, is emptied on both
            // ways out: after it (`release`) and where it goes (`patch`).
            // At the end of a loop, whose jumps go back, it is compared the
            // general way below, which leaves nothing.
            HExprKind::Binary(k @ (BinKind::EqI | BinKind::Eq | BinKind::Ne), a, b, swap)
                if !float_pair(*k, a, b) && (self.back_to.is_none() || !self.owes(a) && !self.owes(b)) =>
            {
                let (x, y) = self.eq_operands(a, b, *swap);
                self.off = e.span.start;
                let i = if *k == BinKind::Ne { Instr::JumpIfEq(x, y, 0) } else { Instr::JumpIfNotEq(x, y, 0) };
                let j = self.emit(i);
                let left: Vec<Reg> = self.owed.iter().copied().filter(|r| *r >= mark).collect();
                if !left.is_empty() {
                    self.at_jump.push((j, left));
                }
                vec![j]
            }
            _ => {
                let r = self.operand(e);
                vec![self.emit(Instr::JumpIfFalse(r, 0))]
            }
        };
        self.release(mark);
        out
    }

    /// Emits code that jumps when `e` is true; returns the jumps to patch.
    fn cond_true(&mut self, e: &HExpr) -> Vec<usize> {
        let mark = self.next;
        let out = match &e.kind {
            HExprKind::Or(a, b) => {
                let mut t = self.cond_true(a);
                t.extend(self.cond_true(b));
                t
            }
            HExprKind::And(a, b) => {
                let f = self.cond_false(a);
                let t = self.cond_true(b);
                let at = self.here();
                self.patch_all(f, at);
                t
            }
            HExprKind::Unary(UnKind::Not, x) => self.cond_false(x),
            HExprKind::Const(HConst::Bool(true)) => vec![self.emit(Instr::Jump(0))],
            HExprKind::Binary(k @ (BinKind::LtI | BinKind::LeI), a, b, false) if small_int(b).is_some() => {
                let ra = self.operand(a);
                let n = small_int(b).unwrap();
                self.off = e.span.start;
                let i = if *k == BinKind::LtI { Instr::JumpIfLtIImm(ra, n, 0) } else { Instr::JumpIfLeIImm(ra, n, 0) };
                vec![self.emit(i)]
            }
            HExprKind::Binary(k @ (BinKind::LtI | BinKind::LeI), a, b, swap) => {
                let ra = self.operand(a);
                let rb = self.operand(b);
                let (x, y) = if *swap { (rb, ra) } else { (ra, rb) };
                self.off = e.span.start;
                // `x < y` is `!(y <= x)` and `x <= y` is `!(y < x)` for ints.
                let i = if *k == BinKind::LtI { Instr::JumpIfNotLeI(y, x, 0) } else { Instr::JumpIfNotLtI(y, x, 0) };
                vec![self.emit(i)]
            }
            // (A comparison of a string, collection or object that is not
            // a variable goes the general way below, which leaves nothing in
            // a temporary: the jump here may go back, where nothing can be
            // emptied any more.)
            HExprKind::Binary(k @ (BinKind::EqI | BinKind::Eq | BinKind::Ne), a, b, swap)
                if !float_pair(*k, a, b) && !self.owes(a) && !self.owes(b) =>
            {
                let (x, y) = self.eq_operands(a, b, *swap);
                self.off = e.span.start;
                let i = if *k == BinKind::Ne { Instr::JumpIfNotEq(x, y, 0) } else { Instr::JumpIfEq(x, y, 0) };
                vec![self.emit(i)]
            }
            _ => {
                let r = self.operand(e);
                vec![self.emit(Instr::JumpIfTrue(r, 0))]
            }
        };
        self.release(mark);
        out
    }

    /// The registers of the operands of `==` or `!=`, in the order they are compared.
    fn eq_operands(&mut self, a: &HExpr, b: &HExpr, swap: bool) -> (Reg, Reg) {
        let ra = self.operand(a);
        let rb = self.operand(b);
        if swap {
            (rb, ra)
        } else {
            (ra, rb)
        }
    }

    // ----- statements ----------------------------------------------------

    fn block(&mut self, stmts: &[HStmt]) {
        for s in stmts {
            let mark = self.next;
            self.stmt(s);
            self.release(mark);
        }
    }

    /// Evaluates the object and keys of a place into registers.
    fn place_regs(&mut self, p: &HPlace) -> (PathBase, Vec<Reg>, Vec<Option<Const>>, bool) {
        let base = match &p.base {
            HPlaceBase::Local(id) => PathBase::Local(self.reg(*id)),
            HPlaceBase::Prop(obj, slot) => {
                let slot = self.prop_slot(*slot);
                PathBase::Prop(self.operand(obj), slot)
            }
        };
        let mut keys = Vec::new();
        let mut create = Vec::new();
        let mut push = false;
        for el in &p.path {
            match el {
                HPathElem::Index(k, c) => {
                    keys.push(self.operand(k));
                    create.push(c.as_ref().map(to_const));
                }
                HPathElem::Push => push = true,
            }
        }
        (base, keys, create, push)
    }

    fn store(&mut self, base: &PathBase, keys: Vec<Reg>, create: Vec<Option<Const>>, push: bool, val: Reg) {
        match (base, keys.is_empty() && !push) {
            (PathBase::Local(r), true) => {
                if *r != val {
                    self.emit(Instr::Move(*r, val));
                }
            }
            (PathBase::Prop(o, slot), true) => {
                self.emit(Instr::SetProp(*o, *slot, val));
            }
            _ => {
                self.emit(Instr::SetPath(Box::new(PathSet { base: base.clone(), keys, create, push, val })));
            }
        }
    }

    /// Reads the current value of a place (without `[]`) into a new register.
    fn load_place(&mut self, base: &PathBase, keys: &[Reg]) -> Reg {
        let cur = self.alloc();
        match base {
            PathBase::Local(r) => {
                self.emit(Instr::Move(cur, *r));
            }
            PathBase::Prop(o, slot) => {
                self.emit(Instr::GetProp(cur, *o, *slot));
            }
        }
        for k in keys {
            self.emit(Instr::Index(cur, cur, *k));
        }
        cur
    }

    fn stmt(&mut self, s: &HStmt) {
        if self.too_big {
            return;
        }
        if self.pc.coverage {
            if let Some(span) = stmt_span(s).filter(|sp| sp.file == self.file) {
                self.emit(Instr::Cover(span.start));
            }
        }
        match s {
            HStmt::Guarded(body) => {
                if self.guarded {
                    for s in body {
                        self.stmt(s);
                    }
                } else {
                    // Jumps out of such HTML are compile errors, so `EndGuard` is
                    // reached unless an exception leaves (the VM then drops the guard).
                    self.guarded = true;
                    self.emit(Instr::GuardOutput);
                    for s in body {
                        self.stmt(s);
                    }
                    self.emit(Instr::EndGuard);
                    self.guarded = false;
                }
            }
            HStmt::Expr(e) => {
                let t = self.alloc();
                self.expr_into(e, t);
                self.keeps(e, t);
            }
            HStmt::Echo(e) => {
                let r = self.operand(e);
                self.emit(Instr::Echo(r));
            }
            HStmt::EchoAttr(e) => {
                let r = self.operand(e);
                self.emit(Instr::EchoAttr(r));
            }
            HStmt::Html(text, scripts) => {
                // `<script` tags get the request's CSP nonce: `<script nonce="...">`.
                let mut from = 0;
                for &at in scripts {
                    let c = self.pc.str_const(&text[from..at]);
                    self.emit(Instr::EchoHtml(c));
                    self.emit(Instr::EchoNonce);
                    from = at;
                }
                if from < text.len() || scripts.is_empty() {
                    let c = self.pc.str_const(&text[from..]);
                    self.emit(Instr::EchoHtml(c));
                }
            }
            HStmt::Assign(p, value) => {
                if let (HPlaceBase::Local(id), true) = (&p.base, p.path.is_empty()) {
                    let r = self.reg(*id);
                    if let Some(rest) = self.self_append(*id, value) {
                        // `$s = $s . $x;` and `$s = "{$s}...";` append in
                        // place, as `$s .= $x;` does: a loop of them took
                        // quadratic time (audit 21: 200,000 passes, 48 s).
                        // What is appended is worked out first, from `$s`
                        // as it was, so the result is the same: also when
                        // it reads `$s`, or throws (nothing is appended).
                        if let [one] = rest {
                            let src = self.operand(one);
                            self.off = value.span.start;
                            self.emit(Instr::AppendStr(r, src));
                            return;
                        }
                        // Several: they are staged, then `$s` itself is
                        // moved in front of them and the join adds them to
                        // it where it is (`op_concat`), in a buffer grown
                        // once. Joining them into a temporary first kept
                        // what is appended twice (audit 21: a string of 60
                        // MB built from two of 30 MB no longer fitted in
                        // 128 MB). When `$s` is staged too (`$s . $a . $s`)
                        // it is not the only holder, and the join builds a
                        // new string as before.
                        let start = self.alloc_n(rest.len() + 1);
                        if self.too_big {
                            return;
                        }
                        for (i, a) in rest.iter().enumerate() {
                            self.expr_into(a, start + 1 + i as u16);
                        }
                        self.emit(Instr::Move(start, r));
                        self.emit(Instr::Null(r));
                        self.off = value.span.start;
                        self.emit(Instr::Concat(r, start, rest.len() as u16 + 1, false));
                        return;
                    }
                    self.expr_into(value, r);
                    return;
                }
                let (base, keys, create, push) = self.place_regs(p);
                let v = self.operand(value);
                self.off = value.span.start;
                self.store(&base, keys, create, push, v);
            }
            HStmt::Compound(p, kind, rhs) => {
                if let (HPlaceBase::Local(id), true) = (&p.base, p.path.is_empty()) {
                    let r = self.reg(*id);
                    self.off = rhs.span.start;
                    match (kind, &rhs.kind) {
                        (BinKind::AddI, HExprKind::Const(HConst::Int(n))) => {
                            self.emit(Instr::IncI(r, *n));
                        }
                        (BinKind::SubI, HExprKind::Const(HConst::Int(n))) if *n != i64::MIN => {
                            self.emit(Instr::IncI(r, -*n));
                        }
                        _ => {
                            let rr = self.operand(rhs);
                            self.off = rhs.span.start;
                            self.emit(bin_instr(*kind, r, r, rr));
                        }
                    }
                    return;
                }
                let (base, keys, create, push) = self.place_regs(p);
                let cur = self.load_place(&base, &keys);
                let rr = self.operand(rhs);
                self.off = rhs.span.start;
                if *kind == BinKind::Concat && !push {
                    // Appended in place: a loop of `.=` on a property or an
                    // element takes linear time, as on a variable.
                    let path = Box::new(PathSet { base, keys, create, push, val: rr });
                    self.emit(Instr::AppendPath { path, cur });
                    return;
                }
                if *kind == BinKind::Concat {
                    let start = self.alloc_n(2);
                    self.emit(Instr::Move(start, cur));
                    self.emit(Instr::Move(start + 1, rr));
                    self.emit(Instr::Concat(cur, start, 2, false));
                } else {
                    self.emit(bin_instr(*kind, cur, cur, rr));
                }
                self.store(&base, keys, create, push, cur);
            }
            HStmt::CoalesceAssign(p, rhs) => {
                let (base, keys, create, push) = self.place_regs(p);
                let cur = self.load_place(&base, &keys);
                let j = self.emit(Instr::JumpIfNotNull(cur, 0));
                self.expr_into(rhs, cur);
                self.store(&base, keys, create, push, cur);
                let end = self.here();
                self.patch(j, end);
                // The value read, or the one stored.
                if reference(&rhs.ty) && !self.owed.contains(&cur) {
                    self.owed.push(cur);
                }
            }
            HStmt::Append(id, rhs) => {
                let r = self.operand(rhs);
                let dst = self.reg(*id);
                self.emit(Instr::AppendStr(dst, r));
            }
            HStmt::If(c, then, els) => {
                let falses = self.cond_false(c);
                self.block(then);
                if els.is_empty() {
                    let end = self.here();
                    self.patch_all(falses, end);
                } else {
                    let j = self.emit(Instr::Jump(0));
                    let else_at = self.here();
                    self.patch_all(falses, else_at);
                    self.block(els);
                    let end = self.here();
                    self.patch(j, end);
                }
            }
            HStmt::Loop { cond, body, step, do_while } => {
                let top = self.loop_start();
                self.loops.push(LoopCtx::new(self.tries.len(), None));
                if *do_while {
                    self.block(body);
                    let cont = self.here();
                    let exits = cond.as_ref().map(|c| self.cond_false(c)).unwrap_or_default();
                    self.emit(Instr::Jump(top));
                    let end = self.here();
                    let lp = self.loops.pop().unwrap();
                    self.patch_all(exits, end);
                    self.end_loop(lp, end, cont);
                } else {
                    // Rotated: the condition is tested once before the loop,
                    // then at the end of each pass, by a jump back to the start
                    // when it holds (one jump a pass instead of two).
                    self.loops.pop();
                    let exits = cond.as_ref().map(|c| self.cond_false(c)).unwrap_or_default();
                    let top = self.loop_start();
                    self.loops.push(LoopCtx::new(self.tries.len(), None));
                    self.block(body);
                    let cont = self.here();
                    self.block(step);
                    match cond {
                        Some(c) => {
                            self.back_to = Some(top);
                            let back = self.cond_true(c);
                            self.back_to = None;
                            self.patch_all(back, top);
                            for r in std::mem::take(&mut self.kept_back) {
                                if !self.pending.contains(&r) {
                                    self.pending.push(r);
                                }
                            }
                        }
                        None => {
                            self.emit(Instr::Jump(top));
                        }
                    }
                    let end = self.here();
                    let lp = self.loops.pop().unwrap();
                    self.patch_all(exits, end);
                    self.end_loop(lp, end, cont);
                }
            }
            HStmt::ForRange { var, from, to, inclusive, body } => {
                let v = self.reg(*var);
                self.expr_into(from, v);
                let end_reg = self.alloc();
                self.expr_into(to, end_reg);
                let exit = if *inclusive {
                    self.emit(Instr::JumpIfNotLeI(v, end_reg, 0))
                } else {
                    self.emit(Instr::JumpIfNotLtI(v, end_reg, 0))
                };
                let top = self.loop_start();
                self.loops.push(LoopCtx::new(self.tries.len(), None));
                self.block(body);
                let cont = self.here();
                self.emit(Instr::IncI(v, 1));
                // Rotated, as `while`: back while `v < end` (`!(end <= v)`), or `v <= end`.
                if *inclusive {
                    self.emit(Instr::JumpIfNotLtI(end_reg, v, top));
                } else {
                    self.emit(Instr::JumpIfNotLeI(end_reg, v, top));
                }
                let end = self.here();
                let lp = self.loops.pop().unwrap();
                self.patch(exit, end);
                self.end_loop(lp, end, cont);
            }
            HStmt::Foreach { subject, key, val, body } if self.is_generator(&subject.ty) => {
                // A loop over a generator closes it however the loop is left
                // (its end, `break`, `return`, an exception): as if in
                // `try { loop } finally { close }`, so a generator waiting at a
                // `yield` runs its `finally` blocks.
                let it = self.alloc();
                self.expr_into(subject, it);
                self.off = subject.span.start;
                self.emit(Instr::GenInit(it));
                let fval = self.alloc();
                let why = self.alloc();
                let fin = FinallyCtx { why, val: fval, entries: Vec::new(), exits: Vec::new() };
                let begin = self.emit(Instr::TryBegin { catch: 0, exc: fval });
                self.tries.push(TryCtx { active: 1, finally: Some(fin) });
                let top = self.loop_start();
                let key = key.map(|k| self.reg(k)).unwrap_or(NO_REG);
                let val = self.reg(*val);
                let next = self.emit(Instr::GenNext { it, key, val, end: 0 });
                self.loops.push(LoopCtx::new(self.tries.len(), Some(it)));
                self.block(body);
                self.emit(Instr::Jump(top));
                let end = self.here();
                let lp = self.loops.pop().unwrap();
                self.patch(next, end);
                self.end_loop(lp, end, top);
                let ctx = self.tries.pop().unwrap();
                if let Some(fin) = ctx.finally {
                    self.finally_block(begin, fin, |c| {
                        c.emit(Instr::GenClose(it));
                        c.emit(Instr::Null(it));
                    });
                }
            }
            HStmt::Yield { key, val, from } => {
                // Moved out by `Yield`: copies, so that a variable keeps its value.
                let k = match key {
                    Some(k) => {
                        let t = self.alloc();
                        self.expr_into(k, t);
                        t
                    }
                    None => NO_REG,
                };
                let v = self.alloc();
                self.expr_into(val, v);
                self.off = val.span.start;
                let at = self.emit(Instr::Yield { key: k, val: v, from: *from, resume: 0 });
                // Where a generator closed here goes on: a `return`.
                self.leave(Exit::RetNull, 0);
                let resume = self.here();
                self.patch(at, resume);
            }
            HStmt::Foreach { subject, key, val, body } => {
                let it = self.alloc_n(2);
                self.expr_into(subject, it);
                self.off = subject.span.start;
                self.emit(Instr::IterInit(it, it));
                let top = self.loop_start();
                let key = key.map(|k| self.reg(k)).unwrap_or(NO_REG);
                let val = self.reg(*val);
                let next = self.emit(Instr::IterNext { it, key, val, end: 0 });
                self.loops.push(LoopCtx::new(self.tries.len(), Some(it)));
                self.block(body);
                self.emit(Instr::Jump(top));
                let end = self.here();
                let lp = self.loops.pop().unwrap();
                self.patch(next, end);
                self.emit(Instr::Null(it));
                self.end_loop(lp, end, top);
            }
            HStmt::Break(level) | HStmt::Continue(level) => {
                let idx = self.loops.len() - *level as usize;
                let far = idx + 1 < self.loops.len();
                if far {
                    self.note_left_loops(idx);
                }
                let exit = if matches!(s, HStmt::Break(_)) { Exit::Break(idx, far) } else { Exit::Continue(idx, far) };
                self.leave(exit, 0);
            }
            HStmt::Return(value, span) => {
                self.off = span.start;
                match value {
                    Some(e) if !self.tries.is_empty() => {
                        // The value is computed before `finally` blocks run, into
                        // the register of the first block it passes, if any.
                        let t = match self.tries.iter().rev().find_map(|t| t.finally.as_ref()) {
                            Some(fin) => fin.val,
                            None => self.alloc(),
                        };
                        self.expr_into(e, t);
                        self.off = span.start;
                        self.leave(Exit::Ret, t);
                    }
                    Some(e) => {
                        let r = self.operand(e);
                        self.emit(Instr::Ret(r));
                    }
                    None => self.leave(Exit::RetNull, 0),
                }
            }
            HStmt::Throw(e) => {
                let r = self.operand(e);
                self.off = e.span.start;
                self.emit(Instr::Throw(r));
            }
            HStmt::Try { body, catches, finally } => {
                let has_catch = !catches.is_empty();
                // Layout: [TryBegin finally] [TryBegin catch] body ...
                let (fin, begin_f) = match finally {
                    Some(_) => {
                        let val = self.alloc();
                        let why = self.alloc();
                        let fin = FinallyCtx { why, val, entries: Vec::new(), exits: Vec::new() };
                        (Some(fin), Some(self.emit(Instr::TryBegin { catch: 0, exc: val })))
                    }
                    None => (None, None),
                };
                let exc = self.alloc();
                let begin_c = if has_catch { Some(self.emit(Instr::TryBegin { catch: 0, exc })) } else { None };
                self.tries.push(TryCtx { active: has_catch as u32 + finally.is_some() as u32, finally: fin });
                self.block(body);
                let mut ends = Vec::new();
                if let Some(begin) = begin_c {
                    self.emit(Instr::TryEnd(1));
                    self.tries.last_mut().unwrap().active -= 1;
                    ends.push(self.emit(Instr::Jump(0)));
                    let catch_at = self.here();
                    self.patch(begin, catch_at);
                    for c in catches {
                        let t = self.alloc();
                        let mut to_body = Vec::new();
                        for class in &c.classes {
                            self.emit(Instr::InstanceOf(t, exc, *class));
                            to_body.push(self.emit(Instr::JumpIfTrue(t, 0)));
                        }
                        let skip = self.emit(Instr::Jump(0));
                        let body_at = self.here();
                        self.patch_all(to_body, body_at);
                        if let Some(v) = c.var {
                            let r = self.reg(v);
                            self.emit(Instr::Move(r, exc));
                        }
                        self.block(&c.body);
                        ends.push(self.emit(Instr::Jump(0)));
                        let next = self.here();
                        self.patch(skip, next);
                    }
                    // No catch matched: rethrow (into the `finally` handler, if any).
                    self.emit(Instr::Throw(exc));
                }
                let after = self.here();
                self.patch_all(ends, after);
                let ctx = self.tries.pop().unwrap();
                if let (Some(begin), Some(f), Some(fin)) = (begin_f, finally, ctx.finally) {
                    self.finally_block(begin, fin, |c| c.block(f));
                }
            }
        }
    }

    /// The end of a `try` with a `finally` block, whose handler was installed
    /// at `begin` and whose code `block` emits: TryEnd, why = 0; start: the
    /// block; then by `why`: on (0), rethrow (1), or continue an exit (2 and
    /// up). The handler sets 1.
    fn finally_block(&mut self, begin: usize, fin: FinallyCtx, block: impl FnOnce(&mut Self)) {
        let FinallyCtx { why, val, entries, exits } = fin;
        self.emit(Instr::TryEnd(1));
        self.emit(Instr::Int(why, 0));
        let start = self.here();
        self.patch_all(entries, start);
        block(self);
        let on = self.emit(Instr::JumpIfLtIImm(why, 1, 0));
        let to_exits = if exits.is_empty() { None } else { Some(self.emit(Instr::JumpIfNotLtIImm(why, 2, 0))) };
        self.emit(Instr::Throw(val));
        if let Some(j) = to_exits {
            let at = self.here();
            self.patch(j, at);
        }
        let n = exits.len();
        for (k, exit) in exits.into_iter().enumerate() {
            // `why` is at least k + 2 here.
            let next = (k + 1 < n).then(|| self.emit(Instr::JumpIfNotLtIImm(why, k as i32 + 3, 0)));
            self.leave(exit, val);
            if let Some(j) = next {
                let at = self.here();
                self.patch(j, at);
            }
        }
        let handler = self.here();
        self.patch(begin, handler);
        self.emit(Instr::Int(why, 1));
        self.emit(Instr::Jump(start));
        let end = self.here();
        self.patch(on, end);
    }

    /// Leaves enclosing `try` statements with `return` (the value in `val`),
    /// `break` or `continue`: removes their handlers, and goes through the
    /// innermost `finally` block on the way, whose code continues from there.
    fn leave(&mut self, exit: Exit, val: Reg) {
        let down_to = match exit {
            Exit::Ret | Exit::RetNull => 0,
            Exit::Break(l, _) | Exit::Continue(l, _) => self.loops[l].tries,
        };
        let mut handlers = 0;
        let mut i = self.tries.len();
        while i > down_to {
            i -= 1;
            handlers += self.tries[i].active;
            if self.tries[i].finally.is_none() {
                continue;
            }
            if handlers > 0 {
                self.emit(Instr::TryEnd(handlers));
            }
            let fin = self.tries[i].finally.as_mut().unwrap();
            let (why, fval) = (fin.why, fin.val);
            let k = match fin.exits.iter().position(|e| *e == exit) {
                Some(k) => k,
                None => {
                    fin.exits.push(exit);
                    fin.exits.len() - 1
                }
            };
            if exit == Exit::Ret && fval != val {
                self.emit(Instr::Move(fval, val));
            }
            self.emit(Instr::Int(why, k as i64 + 2));
            let j = self.emit(Instr::Jump(0));
            self.tries[i].finally.as_mut().unwrap().entries.push(j);
            return;
        }
        // Returning removes the function's handlers anyway.
        if handlers > 0 && !matches!(exit, Exit::Ret | Exit::RetNull) {
            self.emit(Instr::TryEnd(handlers));
        }
        match exit {
            Exit::Ret => {
                self.emit(Instr::Ret(val));
            }
            Exit::RetNull => {
                self.emit(Instr::RetNull);
            }
            Exit::Break(l, far) | Exit::Continue(l, far) => {
                let j = self.emit(Instr::Jump(0));
                let lp = &mut self.loops[l];
                match (exit, far) {
                    (Exit::Break(..), false) => lp.breaks.push(j),
                    (Exit::Break(..), true) => lp.far_breaks.push(j),
                    (_, false) => lp.continues.push(j),
                    (_, true) => lp.far_continues.push(j),
                }
            }
        }
    }

    /// Notes that a `break` or `continue` goes from the innermost loop to
    /// `loops[idx]`, leaving the loops in between. Each loop is noted once
    /// for each loop outside it that is jumped to.
    fn note_left_loops(&mut self, idx: usize) {
        for j in (idx + 1..self.loops.len()).rev() {
            if self.loops[j].left_to.contains(&idx) {
                // So are the loops outside it, up to `idx`.
                break;
            }
            self.loops[j].left_to.push(idx);
            if let Some(it) = self.loops[j].iter {
                if !self.loops[idx].left_iters.contains(&it) {
                    self.loops[idx].left_iters.push(it);
                }
            }
        }
    }

    /// Patches the jumps out of a loop, now that `end` and `cont` (where
    /// `continue` goes) are known. `break N` and `continue N` from loops
    /// inside it go through code that clears the collections of the loops
    /// they leave (their registers are not used after the loop's body).
    fn end_loop(&mut self, lp: LoopCtx, end: u32, cont: u32) {
        self.patch_all(lp.breaks, end);
        self.patch_all(lp.continues, cont);
        if lp.left_iters.is_empty() {
            self.patch_all(lp.far_breaks, end);
            self.patch_all(lp.far_continues, cont);
            return;
        }
        if lp.far_breaks.is_empty() && lp.far_continues.is_empty() {
            return;
        }
        let skip = self.emit(Instr::Jump(0));
        for (jumps, target) in [(lp.far_breaks, end), (lp.far_continues, cont)] {
            if jumps.is_empty() {
                continue;
            }
            let at = self.here();
            self.patch_all(jumps, at);
            for it in &lp.left_iters {
                self.emit(Instr::Null(*it));
            }
            self.emit(Instr::Jump(target));
        }
        let after = self.here();
        self.patch(skip, after);
    }
}

/// Whether a function's body has a `yield` (it is a generator). A closure's
/// body is a function of its own.
fn has_yield(stmts: &[HStmt]) -> bool {
    stmts.iter().any(|s| match s {
        HStmt::Yield { .. } => true,
        HStmt::If(_, a, b) => has_yield(a) || has_yield(b),
        HStmt::Loop { body, step, .. } => has_yield(body) || has_yield(step),
        HStmt::ForRange { body, .. } | HStmt::Foreach { body, .. } | HStmt::Guarded(body) => has_yield(body),
        HStmt::Try { body, catches, finally } => {
            has_yield(body)
                || catches.iter().any(|c| has_yield(&c.body))
                || finally.as_ref().is_some_and(|f| has_yield(f))
        }
        _ => false,
    })
}

/// Where a statement starts, for coverage: its first expression.
fn stmt_span(s: &HStmt) -> Option<phv_syntax::Span> {
    Some(match s {
        HStmt::Expr(e) | HStmt::Echo(e) | HStmt::EchoAttr(e) | HStmt::Throw(e) => e.span,
        HStmt::Assign(_, e) | HStmt::Compound(_, _, e) | HStmt::CoalesceAssign(_, e) | HStmt::Append(_, e) => e.span,
        HStmt::If(c, ..) => c.span,
        HStmt::Loop { cond: Some(c), .. } => c.span,
        HStmt::ForRange { from, .. } => from.span,
        HStmt::Foreach { subject, .. } => subject.span,
        HStmt::Return(_, span) => *span,
        HStmt::Yield { val, .. } => val.span,
        _ => return None,
    })
}

/// The kind of a value of type `t` that native code may hold: an int, bool,
/// float or string, a nullable one, a list or map of them, or an object of a
/// class without type arguments (nullable or not).
fn native_kind(t: &Type) -> Option<ValKind> {
    let scalar = |t: &Type| match t {
        Type::Int => Some(Scalar::Int),
        Type::Bool => Some(Scalar::Bool),
        Type::Float => Some(Scalar::Float),
        Type::Str => Some(Scalar::Str),
        _ => None,
    };
    match t {
        Type::Int => Some(ValKind::Int),
        Type::Bool => Some(ValKind::Bool),
        Type::Float => Some(ValKind::Float),
        Type::Str => Some(ValKind::Str),
        Type::List(e) => Some(ValKind::List(scalar(e)?)),
        Type::Map(k, v) if matches!(**k, Type::Int | Type::Str) => Some(ValKind::Map(scalar(k)?, scalar(v)?)),
        Type::Class(c, args) if args.is_empty() => Some(ValKind::Object(*c)),
        t if t.is_nullable() => match t.without_null() {
            Type::Class(c, args) if args.is_empty() => Some(ValKind::OptObject(c)),
            t => Some(ValKind::Opt(scalar(&t)?)),
        },
        _ => None,
    }
}

/// A function whose every local has a native kind (see `native_kind`) may
/// be compiled natively: a function, a method or a constructor.
fn native_sig(f: &HFunc) -> Option<NativeSig> {
    let kind = native_kind;
    if !matches!(f.kind, FuncKind::Normal | FuncKind::Method | FuncKind::Ctor)
        || !f.captures.is_empty()
        || f.params.len() > 16
    {
        return None;
    }
    if !f.locals.iter().all(|l| kind(&l.ty).is_some()) {
        return None;
    }
    let params = f.params.iter().map(|p| kind(&f.locals[*p as usize].ty)).collect::<Option<Vec<_>>>()?;
    let ret = match &f.ret {
        Type::Void => ValKind::Void,
        t => kind(t)?,
    };
    Some(NativeSig { params, ret })
}

/// Whether `k` compares two numbers, at least one of them a float.
fn float_pair(k: BinKind, a: &HExpr, b: &HExpr) -> bool {
    matches!(k, BinKind::Eq | BinKind::Ne | BinKind::Lt | BinKind::Le | BinKind::Cmp)
        && matches!((&a.ty, &b.ty), (Type::Float, Type::Float) | (Type::Int, Type::Float) | (Type::Float, Type::Int))
}

/// The float form of a comparison, which gives the same results as the generic
/// one once an int operand is converted (`values_equal` and `compare` convert it too).
fn float_cmp(k: BinKind, d: Reg, a: Reg, b: Reg) -> Instr {
    match k {
        BinKind::Eq => Instr::EqF(d, a, b),
        BinKind::Ne => Instr::NeF(d, a, b),
        BinKind::Lt => Instr::LtF(d, a, b),
        BinKind::Le => Instr::LeF(d, a, b),
        _ => Instr::CmpF(d, a, b),
    }
}

/// Whether instruction `i` writes register `r` without reading it, and
/// without running anything first (see `Compiler::settle`). One that may
/// fail instead (an element read, arithmetic) counts only where no handler
/// could go on (`plain`).
fn overwrites(i: &Instr, r: Reg, plain: bool) -> bool {
    use Instr::*;
    match i {
        Int(d, _) | Bool(d, _) | Null(d) | Const(d, _) | NewObject(d, _) | EnumCase(d, ..) => *d == r,
        Move(d, a) | ToStr(d, a) | GetProp(d, a, _) => *d == r && *a != r,
        Concat(d, start, n, _) | NewList(d, start, n) => *d == r && !(*start..*start + *n).contains(&r),
        IncI(..) => false,
        _ => plain && reads_only(i) && dest(i) == Some(r),
    }
}

/// The register an instruction that only computes or reads (`reads_only`)
/// writes.
fn dest(i: &Instr) -> Option<Reg> {
    use Instr::*;
    match i {
        Int(d, ..)
        | Bool(d, ..)
        | Null(d)
        | Const(d, ..)
        | Move(d, ..)
        | IncI(d, ..)
        | AddI(d, ..)
        | SubI(d, ..)
        | MulI(d, ..)
        | ModI(d, ..)
        | NegI(d, ..)
        | AddIImm(d, ..)
        | SubIImm(d, ..)
        | AddF(d, ..)
        | SubF(d, ..)
        | MulF(d, ..)
        | DivF(d, ..)
        | NegF(d, ..)
        | BitAnd(d, ..)
        | BitOr(d, ..)
        | BitXor(d, ..)
        | BitNot(d, ..)
        | Not(d, ..)
        | EqI(d, ..)
        | LtI(d, ..)
        | LeI(d, ..)
        | EqF(d, ..)
        | NeF(d, ..)
        | LtF(d, ..)
        | LeF(d, ..)
        | IntToFloat(d, ..)
        | FloatToInt(d, ..)
        | Eq(d, ..)
        | Ne(d, ..)
        | Lt(d, ..)
        | Le(d, ..)
        | Cmp(d, ..)
        | CmpF(d, ..)
        | ToStr(d, ..)
        | Concat(d, ..)
        | InstanceOf(d, ..)
        | IsType(d, ..)
        | GetProp(d, ..)
        | Index(d, ..)
        | IndexOrNull(d, ..) => Some(*d),
        _ => None,
    }
}

/// Whether instruction `i` only computes or reads: it runs no other code,
/// changes no string or collection in place and does not jump (see
/// `Compiler::settle`).
fn reads_only(i: &Instr) -> bool {
    use Instr::*;
    matches!(
        i,
        Int(..)
            | Bool(..)
            | Null(_)
            | Const(..)
            | Move(..)
            | IncI(..)
            | AddI(..)
            | SubI(..)
            | MulI(..)
            | ModI(..)
            | NegI(..)
            | AddIImm(..)
            | SubIImm(..)
            | AddF(..)
            | SubF(..)
            | MulF(..)
            | DivF(..)
            | NegF(..)
            | BitAnd(..)
            | BitOr(..)
            | BitXor(..)
            | BitNot(..)
            | Not(..)
            | EqI(..)
            | LtI(..)
            | LeI(..)
            | EqF(..)
            | NeF(..)
            | LtF(..)
            | LeF(..)
            | IntToFloat(..)
            | FloatToInt(..)
            | Eq(..)
            | Ne(..)
            | Lt(..)
            | Le(..)
            | Cmp(..)
            | CmpF(..)
            | ToStr(..)
            | Concat(..)
            | InstanceOf(..)
            | IsType(..)
            | GetProp(..)
            | Index(..)
            | IndexOrNull(..)
    )
}

/// Whether a value of type `t` is, or may be, a string, a collection, an
/// object or a closure (not a number, a boolean or `null`).
fn reference(t: &Type) -> bool {
    match t {
        Type::Int | Type::Float | Type::Bool | Type::Null | Type::Void | Type::Never => false,
        Type::Union(members) => members.iter().any(reference),
        _ => true,
    }
}

/// An int constant that fits an immediate operand.
fn small_int(e: &HExpr) -> Option<i32> {
    match e.kind {
        HExprKind::Const(HConst::Int(n)) => i32::try_from(n).ok(),
        HExprKind::Binary(..) | HExprKind::Unary(..) => match fold(e)? {
            HConst::Int(n) => i32::try_from(n).ok(),
            _ => None,
        },
        _ => None,
    }
}

/// The value of `e` when it is made of constants only and computing it can
/// neither fail nor depend on anything at run time (PHP's optimizer folds
/// such expressions too): `60 * 60`, `"a" . "b"`, `-1`, `1.5 * 2.0`,
/// `3 > 2`. An int operation that would overflow, a division, a shift and a
/// power are left to run time, which throws or computes as it always does.
/// At most `FOLD_NODES` nodes are looked at, so a long expression is not
/// walked again at each of its levels.
fn fold(e: &HExpr) -> Option<HConst> {
    let mut budget = FOLD_NODES;
    fold_in(e, &mut budget)
}

const FOLD_NODES: usize = 32;

/// The longest string folding or literal merging makes. Longer joins are left
/// to run time, where the memory limit counts them: without a bound, 2.4 KB of
/// source joining a 1 MiB constant 400 times took 1.6 GB to compile (22nd
/// assessment, C-1). Strings this short are looked up in the constant pool by
/// their text (`ProgCtx::shared_str_const`).
const FOLD_STR_MAX: usize = 4096;

/// The bytes of strings folding and literal merging may make in one
/// compilation; past it joins are left to run time (found by the re-attack
/// of the 22nd assessment's fixes: 240,000 joins of two 2 KiB constants each
/// made a 4 KiB constant, 2.7 GB to compile 2.4 MB of source).
const FOLDED_MAX: usize = 4 << 20;

thread_local! {
    static FOLDED_LEFT: std::cell::Cell<usize> = const { std::cell::Cell::new(FOLDED_MAX) };
}

/// Takes `n` bytes of `FOLDED_MAX`; false when they are not left.
fn take_folded(n: usize) -> bool {
    FOLDED_LEFT.with(|left| match left.get().checked_sub(n) {
        Some(rest) => {
            left.set(rest);
            true
        }
        None => false,
    })
}

/// The parts of a concatenation with each run of constant strings joined
/// (`"a" . "b" . $s` has two parts); None when no run has two. A run stops
/// before it would grow past `FOLD_STR_MAX`; a run of one part is that part.
fn merge_literals(items: &[HExpr]) -> Option<Vec<HExpr>> {
    let lits: Vec<Option<std::rc::Rc<str>>> = items
        .iter()
        .map(|e| match fold(e) {
            Some(HConst::Str(s)) => Some(s),
            _ => None,
        })
        .collect();
    if !lits.windows(2).any(|w| matches!(w, [Some(a), Some(b)] if a.len() + b.len() <= FOLD_STR_MAX)) {
        return None;
    }
    if !take_folded(lits.iter().flatten().map(|s| s.len()).sum()) {
        return None;
    }
    let mut out: Vec<HExpr> = Vec::with_capacity(items.len());
    // The run of literals so far: its parts, and its first part (for the span and type).
    type Run<'a> = Option<(Vec<std::rc::Rc<str>>, usize, &'a HExpr)>;
    let mut run: Run = None;
    let flush = |out: &mut Vec<HExpr>, run: &mut Run| {
        if let Some((parts, _, first)) = run.take() {
            if parts.len() == 1 {
                out.push(first.clone());
            } else {
                out.push(HExpr {
                    kind: HExprKind::Const(HConst::Str(parts.concat().into())),
                    ty: first.ty.clone(),
                    span: first.span,
                });
            }
        }
    };
    for (item, lit) in items.iter().zip(lits) {
        match lit {
            Some(part) => {
                if let Some((parts, len, _)) = &mut run {
                    if *len + part.len() <= FOLD_STR_MAX {
                        *len += part.len();
                        parts.push(part);
                        continue;
                    }
                }
                flush(&mut out, &mut run);
                run = Some((vec![part.clone()], part.len(), item));
            }
            None => {
                flush(&mut out, &mut run);
                out.push(item.clone());
            }
        }
    }
    flush(&mut out, &mut run);
    Some(out)
}

fn fold_in(e: &HExpr, budget: &mut usize) -> Option<HConst> {
    *budget = budget.checked_sub(1)?;
    Some(match &e.kind {
        HExprKind::Const(c @ (HConst::Bool(_) | HConst::Int(_) | HConst::Float(_) | HConst::Str(_))) => c.clone(),
        HExprKind::Unary(k, x) => match (k, fold_in(x, budget)?) {
            (UnKind::NegI, HConst::Int(n)) => HConst::Int(n.checked_neg()?),
            (UnKind::NegF, HConst::Float(f)) => HConst::Float(-f),
            (UnKind::Not, HConst::Bool(b)) => HConst::Bool(!b),
            (UnKind::BitNot, HConst::Int(n)) => HConst::Int(!n),
            _ => return None,
        },
        HExprKind::Binary(k, a, b, swap) => {
            let fa = fold_in(a, budget)?;
            let fb = fold_in(b, budget)?;
            let (x, y) = if *swap { (fb, fa) } else { (fa, fb) };
            match (k, x, y) {
                (BinKind::AddI, HConst::Int(x), HConst::Int(y)) => HConst::Int(x.checked_add(y)?),
                (BinKind::SubI, HConst::Int(x), HConst::Int(y)) => HConst::Int(x.checked_sub(y)?),
                (BinKind::MulI, HConst::Int(x), HConst::Int(y)) => HConst::Int(x.checked_mul(y)?),
                (BinKind::BitAnd, HConst::Int(x), HConst::Int(y)) => HConst::Int(x & y),
                (BinKind::BitOr, HConst::Int(x), HConst::Int(y)) => HConst::Int(x | y),
                (BinKind::BitXor, HConst::Int(x), HConst::Int(y)) => HConst::Int(x ^ y),
                (BinKind::EqI, HConst::Int(x), HConst::Int(y)) => HConst::Bool(x == y),
                (BinKind::LtI, HConst::Int(x), HConst::Int(y)) => HConst::Bool(x < y),
                (BinKind::LeI, HConst::Int(x), HConst::Int(y)) => HConst::Bool(x <= y),
                (BinKind::AddF, HConst::Float(x), HConst::Float(y)) => HConst::Float(x + y),
                (BinKind::SubF, HConst::Float(x), HConst::Float(y)) => HConst::Float(x - y),
                (BinKind::MulF, HConst::Float(x), HConst::Float(y)) => HConst::Float(x * y),
                _ => return None,
            }
        }
        HExprKind::IntToFloat(x) => match fold_in(x, budget)? {
            HConst::Int(n) => HConst::Float(n as f64),
            _ => return None,
        },
        HExprKind::Concat(items, false) => {
            let mut out = String::new();
            for item in items {
                match fold_in(item, budget)? {
                    HConst::Str(part) if out.len() + part.len() <= FOLD_STR_MAX => out.push_str(&part),
                    _ => return None,
                }
            }
            if !take_folded(out.len()) {
                return None;
            }
            HConst::Str(out.into())
        }
        _ => return None,
    })
}

fn bin_instr(k: BinKind, d: Reg, a: Reg, b: Reg) -> Instr {
    match k {
        BinKind::AddI => Instr::AddI(d, a, b),
        BinKind::SubI => Instr::SubI(d, a, b),
        BinKind::MulI => Instr::MulI(d, a, b),
        BinKind::ModI => Instr::ModI(d, a, b),
        BinKind::PowI => Instr::PowI(d, a, b),
        BinKind::AddF => Instr::AddF(d, a, b),
        BinKind::SubF => Instr::SubF(d, a, b),
        BinKind::MulF => Instr::MulF(d, a, b),
        BinKind::DivF => Instr::DivF(d, a, b),
        BinKind::ModF => Instr::ModF(d, a, b),
        BinKind::PowF => Instr::PowF(d, a, b),
        BinKind::BitAnd => Instr::BitAnd(d, a, b),
        BinKind::BitOr => Instr::BitOr(d, a, b),
        BinKind::BitXor => Instr::BitXor(d, a, b),
        BinKind::Shl => Instr::Shl(d, a, b),
        BinKind::Shr => Instr::Shr(d, a, b),
        BinKind::EqI => Instr::EqI(d, a, b),
        BinKind::Eq => Instr::Eq(d, a, b),
        BinKind::Ne => Instr::Ne(d, a, b),
        BinKind::LtI => Instr::LtI(d, a, b),
        BinKind::LeI => Instr::LeI(d, a, b),
        BinKind::Lt => Instr::Lt(d, a, b),
        BinKind::Le => Instr::Le(d, a, b),
        BinKind::Cmp => Instr::Cmp(d, a, b),
        BinKind::Concat => Instr::Concat(d, a, 2, false),
    }
}
