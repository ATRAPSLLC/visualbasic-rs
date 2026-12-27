//! The evaluation and x87 stacks of a procedure, simulated over its control
//! flow.
//!
//! [`StackEffect`] says what one instruction pops and pushes, partly in
//! slots: the arguments of a `Declare` function are a [`Pop::Slots`] run,
//! since the executable does not record their types. Over a whole procedure
//! the producers of those values are known, so [`ProcedureStack::simulate`]
//! walks every path from the entry (and from each `On Error` handler, which
//! the runtime enters with empty stacks), tracks every value with the width
//! its producer pushed, and gives per instruction:
//!
//! - the stacks on entry ([`StackState`]);
//! - the effect with every value resolved ([`ResolvedEffect`]): slot runs
//!   split into the values pushed, and a call whose x87 result depends on an
//!   unknown callee settled by the instruction after it;
//! - or why a path stopped there ([`Cut`]): a call whose argument count only
//!   its (unknown) callee could give, or a pop that found no value of its
//!   width.
//!
//! A count nobody states ([`Pop::Unknown`]: a `VCall*` on an interface whose
//! type library the host does not hold) is settled by the rest of the
//! procedure where only one count balances it: every other count leaves a
//! pop without a value of its width, two paths meeting with other values, a
//! statement starting or an exit leaving values on the stack
//! ([`ProcedureStack::inferred_arities`]). The calls of one member of an
//! interface share its count. Where two counts balance, or nothing after the
//! call tells them apart, the path stays cut.
//!
//! A `GoSub` pushes its return position, on the path into its body only;
//! the body's `Return` pops it, and the instruction after the `GoSub` is
//! reached with the stacks as the `GoSub` found them. A `GoSub` body shared
//! by `GoSub`s at different depths is simulated once per depth, and must
//! find the same statement values at each.
//!
//! The simulation checks what it relies on: two paths reaching an
//! instruction must bring the same values ([`ProcedureStack::merge_conflicts`]).
//! On the compiled fixtures every path that is not cut agrees, every
//! statement (`LargeBos`) starts with no value on the stack, and every exit
//! leaves both stacks empty (`tests/stack.rs`).

use std::collections::{HashMap, HashSet};

use crate::{
    pcode::{
        calltarget::{CallSignature, Callee},
        decoder::Instruction,
        opcode::DispatchTable,
        operand::Operand,
        semantics::OpcodeSemantics,
        stackeffect::{Pop, PrSource, Push, StackEffect},
    },
    vb::control::Guid,
};

/// A value on one of the two stacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StackValue {
    /// A value on the evaluation stack, this many 4-byte slots wide.
    Eval(u8),
    /// A value on the x87 stack.
    X87,
    /// The return position a `GoSub` pushed on the evaluation stack (one
    /// slot).
    GoSubReturn,
}

impl StackValue {
    /// Returns the evaluation-stack slots the value fills: none for an x87
    /// value, one for a `GoSub` return position.
    pub fn slots(&self) -> u32 {
        match self {
            Self::Eval(width) => u32::from(*width),
            Self::X87 => 0,
            Self::GoSubReturn => 1,
        }
    }
}

/// The two stacks at one point of a procedure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct StackState {
    /// The evaluation stack, bottom first: [`StackValue::Eval`] values and
    /// `GoSub` return positions.
    pub eval: Vec<StackValue>,
    /// The values on the x87 stack.
    pub x87: u8,
}

impl StackState {
    /// Returns the evaluation stack's depth in slots.
    pub fn eval_slots(&self) -> u32 {
        self.eval.iter().map(StackValue::slots).sum()
    }

    /// Returns the number of `GoSub` return positions on the stack: how many
    /// `GoSub` bodies the point is inside.
    pub fn gosub_depth(&self) -> usize {
        self.eval
            .iter()
            .filter(|&&value| value == StackValue::GoSubReturn)
            .count()
    }

    /// Returns the slots the values above the innermost `GoSub` return
    /// position fill ([`Self::statement_values`]).
    pub fn statement_slots(&self) -> u32 {
        self.statement_values().iter().map(StackValue::slots).sum()
    }

    /// Returns the values above the innermost `GoSub` return position: the
    /// ones the current statement pushed.
    pub fn statement_values(&self) -> &[StackValue] {
        let start = self
            .eval
            .iter()
            .rposition(|&value| value == StackValue::GoSubReturn)
            .map_or(0, |at| at.saturating_add(1));
        self.eval.get(start..).unwrap_or_default()
    }

    /// Pops one value off the evaluation stack and checks its width.
    fn pop_eval(&mut self, width: u8) -> Result<StackValue, PopFailure> {
        match self.eval.pop() {
            Some(StackValue::Eval(found)) if found == width => Ok(StackValue::Eval(found)),
            Some(found) => Err(PopFailure::Width {
                expected: width,
                found,
            }),
            None => Err(PopFailure::Empty),
        }
    }
}

/// Why a pop failed: the instruction's stated effect disagrees with the
/// values its paths bring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopFailure {
    /// The stack it pops is empty.
    Empty,
    /// The value on top is another one: of another width, or a `GoSub`
    /// return position.
    Width {
        /// The width the instruction pops.
        expected: u8,
        /// The value found.
        found: StackValue,
    },
    /// A run of slots ends inside a value.
    Split {
        /// The slots of the run.
        slots: u16,
    },
    /// A `Return` found no `GoSub` return position on top.
    NoReturnPosition,
}

/// Why the simulation stopped at an instruction.
#[derive(Debug, Clone)]
pub enum Cut {
    /// A call whose arguments only its callee's signature could count: the
    /// callee as [`CallResolver`](super::calltarget::CallResolver) found it
    /// (an [`External`](Callee::External) interface its type library
    /// describes, a `VCall*` on Pr of unknown class), or
    /// `None` without a resolver.
    UnknownCallee(Option<Callee>),
    /// A pop found no value of the width it pops.
    Pop(PopFailure),
}

/// An instruction's effect with every value resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEffect {
    /// The values popped, last operand first (see
    /// [`StackEffect::popped`]); a slot run split into the values that
    /// were pushed.
    pub popped: Vec<StackValue>,
    /// The value pushed, if any: for a `GoSub`, its return position, on the
    /// path into its body.
    pub pushed: Option<StackValue>,
    /// `true` if the x87 result of a call whose callee's return type is
    /// unknown ([`Push::MaybeX87`]) was settled by the instruction after it:
    /// a float result if that instruction takes more x87 values than there
    /// are.
    pub x87_inferred: bool,
}

/// What the simulation found at one instruction.
#[derive(Debug, Clone)]
pub enum InstructionStack {
    /// No simulated path reaches it.
    Unreached,
    /// Reached: the stacks on entry and the instruction's resolved effect.
    Reached {
        /// The stacks before the instruction.
        entry: StackState,
        /// Where Pr was last loaded on the path, before the instruction:
        /// what the simulation passed its resolver.
        pr: Option<PrSource>,
        /// What it pops and pushes.
        effect: ResolvedEffect,
    },
    /// Reached, but the path stops here.
    Cut {
        /// The stacks before the instruction.
        entry: StackState,
        /// Where Pr was last loaded on the path, before the instruction.
        pr: Option<PrSource>,
        /// Why.
        reason: Cut,
    },
}

/// Two paths reaching an instruction with different values on the stacks.
#[derive(Debug, Clone)]
pub struct MergeConflict {
    /// The index of the instruction.
    pub index: usize,
    /// The stacks the first path brought.
    pub first: StackState,
    /// The stacks another path brought.
    pub other: StackState,
}

/// The most simulations of one procedure that settling its unknown counts
/// runs ([`ProcedureStack::inferred_arities`]). Past it no count is ruled
/// out, so the cuts not yet settled stay.
const SETTLE_WALKS: usize = 1024;

/// What one count nobody states belongs to: every call of one member of an
/// interface the host holds no type library for pops the same arguments,
/// so its calls share one count; any other instruction has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Arity {
    /// The member at this byte offset of the vtable of the interface with
    /// this IID.
    Member(Guid, u16),
    /// The instruction at this index.
    At(usize),
}

impl Arity {
    /// The count the instruction at `index`, calling `callee`, stands for.
    fn of(index: usize, callee: Option<&Callee>) -> Self {
        match callee {
            Some(&Callee::External { iid, vtable_offset }) => Self::Member(iid, vtable_offset),
            _ => Self::At(index),
        }
    }
}

/// The stacks of one procedure, per instruction.
#[derive(Debug, Clone)]
pub struct ProcedureStack {
    /// Per instruction, in the order of the instructions simulated.
    pub instructions: Vec<InstructionStack>,
    /// Paths that disagree where they meet.
    pub merge_conflicts: Vec<MergeConflict>,
    /// The instructions paths reach with different Pr sources, by index; the
    /// record keeps the first path's.
    pub pr_conflicts: Vec<usize>,
    /// The instructions reached at more than one `GoSub` depth: a `GoSub`
    /// body entered from the main path and from another body (a nested
    /// `GoSub`), by index.
    ///
    /// Such code is simulated at each depth. The states differ only below
    /// the innermost `GoSub` return position: the statement values above it
    /// ([`StackState::statement_values`]) and the x87 stack are the same at
    /// every depth, or the instruction is a [`MergeConflict`]. The body's
    /// code therefore reads the same however deep it was entered, and its
    /// record in [`instructions`](Self::instructions) is the first depth's.
    pub shared_gosub_code: Vec<usize>,
    /// The instructions whose count of popped slots nobody stated
    /// ([`Pop::Unknown`]) and the procedure settled, by index: the one count
    /// under which every pop finds a value of its width, paths meeting
    /// bring the same values, and statements start and exits leave with no
    /// value on the stack. The calls of one member of an interface whose
    /// type library the host does not hold settle together, at one count.
    /// Their effects pop that many slots as a [`Pop::Slots`] run does.
    pub inferred_arities: Vec<usize>,
}

impl ProcedureStack {
    /// Simulates a procedure: `instructions` are its decoded instructions in
    /// order, `code` its P-Code (for `On ... GoTo` jump tables), `resolve`
    /// gives the signature of a call instruction from the instruction and
    /// where the path last loaded Pr (for instance
    /// [`CallResolver::resolve_with_pr`](super::calltarget::CallResolver::resolve_with_pr)
    /// with the procedure's object). Pr's source follows each path; where
    /// paths meet, the first one's is kept.
    ///
    /// The paths start at the first instruction and at each `On Error`
    /// handler, with empty stacks. A shared `GoSub` body is simulated once
    /// per `GoSub` depth; where an instruction is reached more than once at
    /// one depth, the first path's state is kept.
    ///
    /// A path cut at a count nobody states is simulated again with each
    /// count its stack allows, the first cut first: a count is settled
    /// ([`Self::inferred_arities`]) where it is the only one with which some
    /// counts for the cuts after it balance the procedure, and the path
    /// stays cut at the first count that is not.
    pub fn simulate<'s>(
        instructions: &[Instruction],
        code: &[u8],
        resolve: &dyn Fn(&Instruction, Option<&PrSource>) -> Option<CallSignature<'s>>,
    ) -> Self {
        let first = Self::walk(instructions, code, resolve, &HashMap::new());
        let jump_targets = collect_jump_targets(instructions, code);
        let mut walks = 0_usize;
        let mut settled: HashMap<Arity, u16> = HashMap::new();
        let mut walk = first;
        loop {
            let Some((arity, min_slots, depth)) = walk.open_count(instructions) else {
                return walk;
            };
            // A settled count is a `Pop::Slots` run, at most `u16::MAX`
            // slots; a deeper statement stays cut.
            let Ok(depth) = u16::try_from(depth) else {
                return walk;
            };
            if min_slots > depth {
                return walk;
            }
            // The counts with a way to balance the rest of the procedure. A
            // count whose search runs out of walks may have one.
            let mut viable = (min_slots..=depth).filter(|&slots| {
                let mut next = settled.clone();
                next.insert(arity, slots);
                Self::balances_somehow(instructions, code, &jump_targets, resolve, next, &mut walks)
            });
            let (Some(slots), None) = (viable.next(), viable.next()) else {
                return walk;
            };
            settled.insert(arity, slots);
            walk = Self::walk(instructions, code, resolve, &settled);
        }
    }

    /// The first instruction a path is cut at for a count nobody states:
    /// what its count belongs to, the least it must pop, and the slots the
    /// statement's values fill there, the most it can pop.
    fn open_count(&self, instructions: &[Instruction]) -> Option<(Arity, u16, u32)> {
        self.instructions
            .iter()
            .enumerate()
            .find_map(|(index, record)| match record {
                InstructionStack::Cut {
                    entry,
                    reason: Cut::UnknownCallee(callee),
                    ..
                } => {
                    let min_slots = instructions
                        .get(index)
                        .filter(|insn| is_hidden_return_vcall(insn))
                        .map_or(0, |_| 1);
                    Some((
                        Arity::of(index, callee.as_ref()),
                        min_slots,
                        entry.statement_slots(),
                    ))
                }
                _ => None,
            })
    }

    /// Whether some counts for the cuts `settled` leaves open balance the
    /// procedure ([`Self::balances`]), searched depth first with an explicit
    /// stack; `true` once the search would need more than [`SETTLE_WALKS`]
    /// simulations (`walks` counts them across searches), since it then
    /// cannot rule any out.
    fn balances_somehow<'s>(
        instructions: &[Instruction],
        code: &[u8],
        jump_targets: &HashSet<usize>,
        resolve: &dyn Fn(&Instruction, Option<&PrSource>) -> Option<CallSignature<'s>>,
        settled: HashMap<Arity, u16>,
        walks: &mut usize,
    ) -> bool {
        let mut pending = vec![settled];
        while let Some(settled) = pending.pop() {
            if *walks >= SETTLE_WALKS {
                return true;
            }
            *walks = walks.saturating_add(1);
            let walk = Self::walk(instructions, code, resolve, &settled);
            if !walk.balances(instructions, code, jump_targets) {
                continue;
            }
            let Some((arity, min_slots, depth)) = walk.open_count(instructions) else {
                return true;
            };
            // More counts than the walks left to try them: none is ruled
            // out.
            let room = SETTLE_WALKS
                .saturating_sub(*walks)
                .saturating_sub(pending.len());
            let Ok(depth) = u16::try_from(depth) else {
                return true;
            };
            if min_slots > depth {
                continue;
            }
            if usize::from(depth.saturating_sub(min_slots)) >= room {
                return true;
            }
            pending.extend((min_slots..=depth).map(|slots| {
                let mut next = settled.clone();
                next.insert(arity, slots);
                next
            }));
        }
        false
    }

    /// Whether nothing the simulation reached breaks the balance a compiled
    /// procedure keeps: no pop without a value of its width, no two paths
    /// meeting with other values, no statement start or exit with a value on
    /// the stack, hidden-return vtable calls pop at least their hidden return
    /// pointer, void primary `VCallFPR8` statements leave the evaluation stack
    /// empty, and a call after a non-`NoPop` frame store never pops values
    /// below the store before the stored slot is referenced. A path cut at an
    /// unknown count says nothing past the cut.
    fn balances(
        &self,
        instructions: &[Instruction],
        code: &[u8],
        jump_targets: &HashSet<usize>,
    ) -> bool {
        self.merge_conflicts.is_empty()
            && instructions
                .iter()
                .zip(&self.instructions)
                .all(|(insn, record)| match record {
                    InstructionStack::Cut {
                        reason: Cut::Pop(_),
                        ..
                    } => false,
                    InstructionStack::Reached { entry, effect, .. } => {
                        let popped_slots: u32 = effect.popped.iter().map(StackValue::slots).sum();
                        let pushed_slots: u32 = effect.pushed.as_ref().map_or(0, StackValue::slots);
                        let after_eval = entry
                            .statement_slots()
                            .saturating_sub(popped_slots)
                            .saturating_add(pushed_slots);
                        let hidden_ok = !is_hidden_return_vcall(insn)
                            || (popped_slots >= 1 && effect.pushed.is_none());
                        let void_vcall_ok = !(is_primary_vcall_fpr8(insn)
                            && effect.pushed.is_none())
                            || after_eval == 0;
                        hidden_ok
                            && void_vcall_ok
                            && (!insn.is_bos() || entry.statement_values().is_empty())
                            && (!matches!(insn.info.semantics, OpcodeSemantics::Return)
                                || (entry.eval.is_empty() && entry.x87 == 0))
                    }
                    InstructionStack::Cut { .. } | InstructionStack::Unreached => true,
                })
            && self.spill_order_holds(instructions, code, jump_targets)
    }

    /// Verifies VB6's nested expression-evaluation invariant across frame
    /// spills: when a non-`NoPop` frame store (`FSt* slot`) leaves values on
    /// the evaluation stack underneath it, no call on the straight-line path
    /// before `slot` is referenced may pop those underlying values.
    fn spill_order_holds(
        &self,
        instructions: &[Instruction],
        code: &[u8],
        jump_targets: &HashSet<usize>,
    ) -> bool {
        for (index, (insn, record)) in instructions.iter().zip(&self.instructions).enumerate() {
            let Some(slot) = popping_frame_store_slot(insn) else {
                continue;
            };
            let InstructionStack::Reached { entry, effect, .. } = record else {
                continue;
            };
            let popped_slots: u32 = effect.popped.iter().map(StackValue::slots).sum();
            let pushed_slots: u32 = effect.pushed.as_ref().map_or(0, StackValue::slots);
            let protected = entry
                .statement_slots()
                .saturating_sub(popped_slots)
                .saturating_add(pushed_slots);
            if protected == 0 {
                continue;
            }
            let mut floor = protected;
            for (next_index, next) in instructions
                .iter()
                .enumerate()
                .skip(index.saturating_add(1))
            {
                if jump_targets.contains(&next_index) {
                    break;
                }
                if next.is_bos()
                    || next.info.is_terminator()
                    || next.jump_targets(code).next().is_some()
                    || references_frame_slot(next, slot)
                {
                    break;
                }
                let Some(InstructionStack::Reached {
                    entry: next_entry,
                    effect: next_effect,
                    ..
                }) = self.instructions.get(next_index)
                else {
                    break;
                };
                let next_popped: u32 = next_effect.popped.iter().map(StackValue::slots).sum();
                let after_pop = next_entry.statement_slots().saturating_sub(next_popped);
                if after_pop < floor {
                    if matches!(next.info.semantics, OpcodeSemantics::Call { .. }) {
                        return false;
                    }
                    floor = after_pop;
                }
            }
        }
        true
    }

    /// Simulates the procedure's paths once, popping `settled` slots where
    /// an instruction's count is unknown ([`Pop::Unknown`]) and the map
    /// holds what the count belongs to ([`Arity::of`]).
    fn walk<'s>(
        instructions: &[Instruction],
        code: &[u8],
        resolve: &dyn Fn(&Instruction, Option<&PrSource>) -> Option<CallSignature<'s>>,
        settled: &HashMap<Arity, u16>,
    ) -> Self {
        let mut inferred_arities = Vec::new();
        let at: HashMap<u16, usize> = instructions
            .iter()
            .enumerate()
            .map(|(index, insn)| (insn.offset, index))
            .collect();
        let mut result: Vec<InstructionStack> = instructions
            .iter()
            .map(|_| InstructionStack::Unreached)
            .collect();
        let mut merge_conflicts = Vec::new();
        let mut seen: HashMap<(usize, usize), StackState> = HashMap::new();
        // The first state per instruction, at whichever GoSub depth.
        let mut statement: HashMap<usize, StackState> = HashMap::new();
        let mut first_pr: HashMap<usize, Option<PrSource>> = HashMap::new();
        let mut pr_conflicts = Vec::new();
        let mut work: Vec<(usize, StackState, Option<PrSource>)> =
            vec![(0, StackState::default(), None)];
        for insn in instructions {
            if matches!(insn.info.semantics, OpcodeSemantics::OnError) {
                work.extend(
                    insn.jump_targets(code)
                        .filter_map(|target| at.get(&target))
                        .map(|&index| (index, StackState::default(), None)),
                );
            }
        }

        while let Some((index, state, pr)) = work.pop() {
            let Some(insn) = instructions.get(index) else {
                continue;
            };
            match first_pr.get(&index) {
                Some(first) if *first != pr => pr_conflicts.push(index),
                Some(_) => {}
                None => {
                    first_pr.insert(index, pr);
                }
            }
            let key = (index, state.gosub_depth());
            if let Some(first) = seen.get(&key) {
                if *first != state {
                    merge_conflicts.push(MergeConflict {
                        index,
                        first: first.clone(),
                        other: state,
                    });
                }
                continue;
            }
            // A GoSub body reached at another depth must hold the same
            // statement values: its code then reads the same at each.
            match statement.get(&index) {
                Some(first)
                    if first.statement_values() != state.statement_values()
                        || first.x87 != state.x87 =>
                {
                    merge_conflicts.push(MergeConflict {
                        index,
                        first: first.clone(),
                        other: state.clone(),
                    });
                }
                Some(_) => {}
                None => {
                    statement.insert(index, state.clone());
                }
            }
            seen.insert(key, state.clone());
            let call = resolve(insn, pr.as_ref());
            let mut effect = insn.stack_effect(call.as_ref());
            if effect.popped.contains(&Pop::Unknown)
                && let Some(&slots) =
                    settled.get(&Arity::of(index, call.as_ref().map(|call| &call.callee)))
            {
                for pop in &mut effect.popped {
                    if *pop == Pop::Unknown {
                        *pop = Pop::Slots(slots);
                    }
                }
                inferred_arities.push(index);
            }
            let pr_before = pr;
            let pr = effect.pr.or(pr);
            let next_fpu_pops = instructions
                .get(index.saturating_add(1))
                .map_or(0, |next| next.info.fpu_pops);
            let semantics = insn.info.semantics;
            let mut after = state.clone();
            let resolved = match Self::step(&mut after, &effect, semantics, next_fpu_pops) {
                Ok(resolved) => resolved,
                Err(reason) => {
                    let reason = match reason {
                        Cut::UnknownCallee(_) => Cut::UnknownCallee(call.map(|c| c.callee)),
                        other => other,
                    };
                    Self::record(
                        &mut result,
                        index,
                        InstructionStack::Cut {
                            entry: state,
                            pr: pr_before,
                            reason,
                        },
                    );
                    continue;
                }
            };
            let gosub = matches!(semantics, OpcodeSemantics::GoSub);
            Self::record(
                &mut result,
                index,
                InstructionStack::Reached {
                    entry: state,
                    pr: pr_before,
                    effect: resolved,
                },
            );
            if matches!(
                semantics,
                OpcodeSemantics::Return | OpcodeSemantics::Resume | OpcodeSemantics::GoSubReturn
            ) {
                continue;
            }
            // The jump targets (an On Error handler is an entry of its own),
            // then the next instruction unless control never falls through.
            if !matches!(semantics, OpcodeSemantics::OnError) {
                let mut into = after.clone();
                if gosub {
                    into.eval.push(StackValue::GoSubReturn);
                }
                work.extend(
                    insn.jump_targets(code)
                        .filter_map(|target| at.get(&target))
                        .map(|&target| (target, into.clone(), pr)),
                );
            }
            if !insn.info.is_terminator() {
                work.push((index.saturating_add(1), after, pr));
            }
        }
        let mut depths: HashMap<usize, usize> = HashMap::new();
        for &(index, _) in seen.keys() {
            let count = depths.entry(index).or_default();
            *count = count.saturating_add(1);
        }
        let mut shared_gosub_code: Vec<usize> = depths
            .into_iter()
            .filter(|&(_, count)| count > 1)
            .map(|(index, _)| index)
            .collect();
        shared_gosub_code.sort_unstable();
        pr_conflicts.sort_unstable();
        pr_conflicts.dedup();
        inferred_arities.sort_unstable();
        inferred_arities.dedup();
        Self {
            instructions: result,
            merge_conflicts,
            pr_conflicts,
            shared_gosub_code,
            inferred_arities,
        }
    }

    /// Keeps the first record of an instruction reached at several `GoSub`
    /// depths.
    fn record(result: &mut [InstructionStack], index: usize, record: InstructionStack) {
        if let Some(slot) = result.get_mut(index)
            && matches!(slot, InstructionStack::Unreached)
        {
            *slot = record;
        }
    }

    /// Applies one effect to `state`, resolving its values.
    fn step(
        state: &mut StackState,
        effect: &StackEffect,
        semantics: OpcodeSemantics,
        next_fpu_pops: u8,
    ) -> Result<ResolvedEffect, Cut> {
        let mut popped = Vec::with_capacity(effect.popped.len());
        if matches!(semantics, OpcodeSemantics::GoSubReturn) {
            return match state.eval.pop() {
                Some(StackValue::GoSubReturn) => Ok(ResolvedEffect {
                    popped: vec![StackValue::GoSubReturn],
                    pushed: None,
                    x87_inferred: false,
                }),
                _ => Err(Cut::Pop(PopFailure::NoReturnPosition)),
            };
        }
        if effect.popped.contains(&Pop::Unknown) {
            return Err(Cut::UnknownCallee(None));
        }
        for pop in &effect.popped {
            match *pop {
                Pop::Eval(width) => popped.push(state.pop_eval(width).map_err(Cut::Pop)?),
                Pop::X87 => {
                    state.x87 = state
                        .x87
                        .checked_sub(1)
                        .ok_or(Cut::Pop(PopFailure::Empty))?;
                    popped.push(StackValue::X87);
                }
                Pop::Slots(slots) => {
                    let mut left = u32::from(slots);
                    while left > 0 {
                        match state.eval.pop() {
                            Some(StackValue::Eval(width)) if u32::from(width) <= left => {
                                left = left.saturating_sub(u32::from(width));
                                popped.push(StackValue::Eval(width));
                            }
                            Some(StackValue::Eval(_)) => {
                                return Err(Cut::Pop(PopFailure::Split { slots }));
                            }
                            Some(found) => {
                                return Err(Cut::Pop(PopFailure::Width { expected: 1, found }));
                            }
                            None => return Err(Cut::Pop(PopFailure::Empty)),
                        }
                    }
                }
                Pop::Unknown => return Err(Cut::UnknownCallee(None)),
            }
        }
        let mut x87_inferred = false;
        let pushed = match effect.pushed {
            _ if matches!(semantics, OpcodeSemantics::GoSub) => Some(StackValue::GoSubReturn),
            Some(Push::Eval(width)) => {
                state.eval.push(StackValue::Eval(width));
                Some(StackValue::Eval(width))
            }
            Some(Push::X87) => {
                state.x87 = state.x87.saturating_add(1);
                Some(StackValue::X87)
            }
            Some(Push::MaybeX87) => {
                x87_inferred = true;
                if next_fpu_pops > state.x87 {
                    state.x87 = state.x87.saturating_add(1);
                    Some(StackValue::X87)
                } else {
                    None
                }
            }
            None => None,
        };
        Ok(ResolvedEffect {
            popped,
            pushed,
            x87_inferred,
        })
    }

    /// Returns the instructions where a path stopped, with the reason.
    pub fn cuts(&self) -> impl Iterator<Item = (usize, &Cut)> {
        self.instructions
            .iter()
            .enumerate()
            .filter_map(|(index, record)| match record {
                InstructionStack::Cut { reason, .. } => Some((index, reason)),
                _ => None,
            })
    }

    /// Returns `true` if every instruction some path reaches was simulated
    /// with no cut and no conflict.
    pub fn is_complete(&self) -> bool {
        self.cuts().next().is_none() && self.merge_conflicts.is_empty()
    }
}

/// Returns `true` for the Lead4 hidden-return vtable call opcodes (`0xFF 0x2B`
/// `VCallFPR8` and `0xFF 0x2C` `ThisVCallHidden`), which pass a hidden
/// return-value pointer on the evaluation stack and never return on the x87
/// stack.
fn is_hidden_return_vcall(insn: &Instruction) -> bool {
    insn.info.table == DispatchTable::Lead4 && matches!(insn.info.index, 0x2B | 0x2C)
}

/// Returns `true` for the primary `VCallFPR8` opcode (`0x0E`), which VB6 emits
/// for float-returning vtable functions and for void `Sub` vtable statements.
fn is_primary_vcall_fpr8(insn: &Instruction) -> bool {
    insn.info.table == DispatchTable::Primary && insn.info.index == 0x0E
}

/// Returns the destination frame slot of a popping frame store (`FSt*`,
/// excluding `NoPop` variants).
fn popping_frame_store_slot(insn: &Instruction) -> Option<i16> {
    let mnemonic = insn.info.mnemonic;
    if !mnemonic.starts_with("FSt") || mnemonic.contains("NoPop") {
        return None;
    }
    match insn.operands[0] {
        Some(Operand::StackVar(slot)) => Some(slot),
        _ => None,
    }
}

/// Returns `true` if any operand of `insn` names frame `slot`.
fn references_frame_slot(insn: &Instruction, slot: i16) -> bool {
    insn.operands
        .iter()
        .flatten()
        .any(|operand| matches!(operand, Operand::StackVar(other) if *other == slot))
}

/// Collects the instruction indices targeted by any branch or `On Error`
/// handler in `instructions`.
fn collect_jump_targets(instructions: &[Instruction], code: &[u8]) -> HashSet<usize> {
    let at: HashMap<u16, usize> = instructions
        .iter()
        .enumerate()
        .map(|(index, insn)| (insn.offset, index))
        .collect();
    let mut targets = HashSet::new();
    for insn in instructions {
        for offset in insn.jump_targets(code) {
            if let Some(&target) = at.get(&offset) {
                targets.insert(target);
            }
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pcode::decoder::InstructionIterator;

    fn simulate(code: &[u8]) -> (Vec<Instruction>, ProcedureStack) {
        let instructions: Vec<Instruction> = InstructionIterator::new(code, code.len() as u16)
            .collect::<Result<_, _>>()
            .unwrap();
        let stack = ProcedureStack::simulate(&instructions, code, &|_, _| None);
        (instructions, stack)
    }

    #[test]
    fn test_literal_store() {
        // LitI4 1; FStR4 var_88; ExitProc
        let (_, stack) = simulate(&[0xF5, 1, 0, 0, 0, 0x71, 0x78, 0xFF, 0x14]);
        assert!(stack.is_complete());
        let InstructionStack::Reached { entry, effect, .. } = &stack.instructions[1] else {
            panic!("{:?}", stack.instructions[1]);
        };
        assert_eq!(entry.eval, vec![StackValue::Eval(1)]);
        assert_eq!(effect.popped, vec![StackValue::Eval(1)]);
        let InstructionStack::Reached { entry, .. } = &stack.instructions[2] else {
            panic!();
        };
        assert_eq!(entry, &StackState::default());
    }

    #[test]
    fn test_gosub_return_position() {
        // Gosub loc_0005; ExitProc; Return
        let (instructions, stack) = simulate(&[0xFD, 0x0A, 0x05, 0x00, 0x14, 0xFC, 0xC9]);
        assert_eq!(instructions[2].info.mnemonic, "Return");
        assert!(stack.is_complete(), "{stack:?}");
        let InstructionStack::Reached { entry, effect, .. } = &stack.instructions[2] else {
            panic!();
        };
        assert_eq!(entry.eval, vec![StackValue::GoSubReturn]);
        assert_eq!(entry.gosub_depth(), 1);
        assert!(entry.statement_values().is_empty());
        assert_eq!(effect.popped, vec![StackValue::GoSubReturn]);
        // Past the GoSub, the stack is as the GoSub found it.
        let InstructionStack::Reached { entry, .. } = &stack.instructions[1] else {
            panic!();
        };
        assert!(entry.eval.is_empty());
    }

    #[test]
    fn test_nested_gosub_reads_the_same_at_each_depth() {
        // Gosub loc_0009; Gosub loc_000B; ExitProc;
        // loc_0009: Return; loc_000B: Gosub loc_0009; Return
        let (instructions, stack) = simulate(&[
            0xFD, 0x0A, 0x09, 0x00, 0xFD, 0x0A, 0x0B, 0x00, 0x14, 0xFC, 0xC9, 0xFD, 0x0A, 0x09,
            0x00, 0xFC, 0xC9,
        ]);
        assert_eq!(instructions[3].offset, 9);
        assert!(stack.is_complete(), "{stack:?}");
        assert_eq!(stack.shared_gosub_code, vec![3]);
    }

    #[test]
    fn test_shared_gosub_body_with_other_statement_values_conflicts() {
        // Gosub loc_0011; LitI4 1; LitI4 1; Branch loc_0016;
        // loc_0011: LitI4 1; loc_0016: FStR4 var_88; Return
        // loc_0016 is reached in the body with one value and from the main
        // path with two.
        let (instructions, stack) = simulate(&[
            0xFD, 0x0A, 0x11, 0x00, 0xF5, 0x01, 0x00, 0x00, 0x00, 0xF5, 0x01, 0x00, 0x00, 0x00,
            0x1E, 0x16, 0x00, 0xF5, 0x01, 0x00, 0x00, 0x00, 0x71, 0x78, 0xFF, 0xFC, 0xC9,
        ]);
        assert_eq!(instructions[5].offset, 0x16);
        assert!(stack.shared_gosub_code.contains(&5), "{stack:?}");
        assert!(
            stack.merge_conflicts.iter().any(|c| c.index == 5),
            "{stack:?}"
        );
        assert!(!stack.is_complete());
    }

    #[test]
    fn test_an_unknown_count_is_settled_by_the_exit() {
        // LitI4 1; LitI4 2; VCallHresult (no signature); ExitProc: only
        // two slots popped leave the exit with an empty stack.
        let (_, stack) = simulate(&[
            0xF5, 0x01, 0x00, 0x00, 0x00, 0xF5, 0x02, 0x00, 0x00, 0x00, 0x0D, 0x00, 0x00, 0x0C,
            0x00, 0x14,
        ]);
        assert!(stack.is_complete(), "{stack:?}");
        assert_eq!(stack.inferred_arities, vec![2]);
        let InstructionStack::Reached { effect, .. } = &stack.instructions[2] else {
            panic!("{:?}", stack.instructions[2]);
        };
        assert_eq!(
            effect.popped,
            vec![StackValue::Eval(1), StackValue::Eval(1)]
        );
    }

    #[test]
    fn test_two_counts_that_balance_stay_cut() {
        // LitI4 1; VCallHresult; VCallHresult; ExitProc: the first call
        // popping the value balances the exit as well as the second one
        // popping it, so neither count is settled.
        let (_, stack) = simulate(&[
            0xF5, 0x01, 0x00, 0x00, 0x00, 0x0D, 0x00, 0x00, 0x0C, 0x00, 0x0D, 0x00, 0x00, 0x10,
            0x00, 0x14,
        ]);
        assert!(stack.inferred_arities.is_empty(), "{stack:?}");
        assert!(matches!(
            stack.instructions[1],
            InstructionStack::Cut {
                reason: Cut::UnknownCallee(None),
                ..
            }
        ));
    }

    #[test]
    fn test_calls_of_one_member_share_their_count() {
        // LitI4 1; VCallHresult; LitI4 2; VCallHresult; ExitProc. Popped one
        // count per call, (1, 1) and (0, 2) both balance; calls of one
        // member of an interface pop the same count, and only 1 does. The
        // control: calls of two members stay cut.
        let code = [
            0xF5, 0x01, 0x00, 0x00, 0x00, 0x0D, 0x00, 0x00, 0x0C, 0x00, 0xF5, 0x02, 0x00, 0x00,
            0x00, 0x0D, 0x00, 0x00, 0x0C, 0x00, 0x14,
        ];
        let instructions: Vec<Instruction> = InstructionIterator::new(&code, code.len() as u16)
            .collect::<Result<_, _>>()
            .unwrap();
        let member = |vtable_offset: u16| CallSignature {
            callee: Callee::External {
                iid: Guid { bytes: [0x11; 16] },
                vtable_offset,
            },
            arg_slots: None,
            arg_widths: None,
            signature: None,
            float_result: Some(false),
        };
        let one = ProcedureStack::simulate(&instructions, &code, &|insn, _| {
            (insn.info.mnemonic == "VCallHresult").then(|| member(0x0C))
        });
        assert!(one.is_complete(), "{one:?}");
        assert_eq!(one.inferred_arities, vec![1, 3]);
        let two = ProcedureStack::simulate(&instructions, &code, &|insn, _| {
            (insn.info.mnemonic == "VCallHresult").then(|| member(0x0C + insn.offset))
        });
        assert!(two.inferred_arities.is_empty(), "{two:?}");
        assert!(!two.is_complete());
    }

    #[test]
    fn test_hidden_return_vcall_pops_at_least_one_slot() {
        // FLdRfVar var_88; Lead4 VCallFPR8 (0xFF 0x2B, hidden return ptr);
        // VCallAd (0x0F, 0 args); FStR4 var_8C; ExitProc
        // Without the hidden-return minimum of 1 slot, (0, 1) and (1, 0) both
        // balance; with it, only (1, 0) is valid.
        let code = [
            0x04, 0x78, 0xFF, // FLdRfVar -0x88
            0xFF, 0x2B, 0x30, 0x00, // Lead4 VCallFPR8 +0x30
            0x0F, 0x34, 0x00, // VCallAd +0x34
            0x71, 0x74, 0xFF, // FStR4 -0x8C
            0x14, // ExitProc
        ];
        let (_, stack) = simulate(&code);
        assert!(stack.is_complete(), "{stack:?}");
        assert_eq!(stack.inferred_arities, vec![1, 2]);
        let InstructionStack::Reached { effect: first, .. } = &stack.instructions[1] else {
            panic!("{:?}", stack.instructions[1]);
        };
        assert_eq!(first.popped, vec![StackValue::Eval(1)]);
        let InstructionStack::Reached { effect: second, .. } = &stack.instructions[2] else {
            panic!("{:?}", stack.instructions[2]);
        };
        assert!(second.popped.is_empty());
    }

    #[test]
    fn test_void_primary_vcall_fpr8_clears_statement_stack() {
        // LitI4 1; Primary VCallFPR8 (0x0E, void Sub); LitI4 2; VCallAd; FStR4; ExitProc
        // Because primary 0x0E pushes neither eval nor x87, it is a void Sub
        // statement and must consume the entire statement stack (1 slot),
        // leaving VCallAd with only its own 1-slot argument.
        let code = [
            0xF5, 0x01, 0x00, 0x00, 0x00, // LitI4 1
            0x0E, 0x3C, 0x00, // Primary VCallFPR8 +0x3C
            0xF5, 0x02, 0x00, 0x00, 0x00, // LitI4 2
            0x0F, 0x40, 0x00, // VCallAd +0x40
            0x71, 0x74, 0xFF, // FStR4 -0x8C
            0x14, // ExitProc
        ];
        let (_, stack) = simulate(&code);
        assert!(stack.is_complete(), "{stack:?}");
        assert_eq!(stack.inferred_arities, vec![1, 3]);
        let InstructionStack::Reached { effect: first, .. } = &stack.instructions[1] else {
            panic!("{:?}", stack.instructions[1]);
        };
        assert_eq!(first.popped, vec![StackValue::Eval(1)]);
        let InstructionStack::Reached { effect: second, .. } = &stack.instructions[3] else {
            panic!("{:?}", stack.instructions[3]);
        };
        assert_eq!(second.popped, vec![StackValue::Eval(1)]);
    }

    #[test]
    fn test_spill_store_protects_earlier_values_from_unrelated_call() {
        // LitI4 1; VCallAd; FStR4 var_88; LitI4 2; VCallHresult; ILdRf var_88; FStR4 var_8C; ExitProc
        // Because var_88 is not referenced before VCallHresult, VCallHresult
        // cannot pop LitI4 1 from before FStR4 var_88, uniquely settling both
        // calls to 1 slot each.
        let code = [
            0xF5, 0x01, 0x00, 0x00, 0x00, // LitI4 1
            0x0F, 0x40, 0x00, // VCallAd +0x40
            0x71, 0x78, 0xFF, // FStR4 -0x88
            0xF5, 0x02, 0x00, 0x00, 0x00, // LitI4 2
            0x0D, 0x00, 0x00, 0x44, 0x00, // VCallHresult +0x44
            0x6C, 0x78, 0xFF, // ILdRf -0x88
            0x71, 0x74, 0xFF, // FStR4 -0x8C
            0x14, // ExitProc
        ];
        let (_, stack) = simulate(&code);
        assert!(stack.is_complete(), "{stack:?}");
        assert_eq!(stack.inferred_arities, vec![1, 4]);
        let InstructionStack::Reached { effect: first, .. } = &stack.instructions[1] else {
            panic!("{:?}", stack.instructions[1]);
        };
        assert_eq!(first.popped, vec![StackValue::Eval(1)]);
        let InstructionStack::Reached { effect: second, .. } = &stack.instructions[4] else {
            panic!("{:?}", stack.instructions[4]);
        };
        assert_eq!(second.popped, vec![StackValue::Eval(1)]);
    }

    #[test]
    fn test_pop_failure_cuts_the_path() {
        // AddI4 on an empty stack.
        let (_, stack) = simulate(&[0xAA, 0x14]);
        assert!(matches!(
            stack.instructions[0],
            InstructionStack::Cut {
                reason: Cut::Pop(PopFailure::Empty),
                ..
            }
        ));
        assert!(matches!(stack.instructions[1], InstructionStack::Unreached));
        assert!(!stack.is_complete());
    }
}
