//! The stack effects, checked against the compiled fixtures.
//!
//! Every procedure is simulated over its control flow
//! ([`ProcedureStack::simulate`]): each value pushed has the width its
//! producer states, each pop must find a value of the width the consumer
//! states, the paths that meet at a jump target must agree, and the stack
//! must be empty where a statement begins (`LargeBos`) and where the
//! procedure returns - except for the return positions of the `GoSub`s the
//! path is inside. A coverage census lists the opcodes the fixtures
//! exercise.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs,
};

use visualbasic::{
    VbProject,
    pcode::{
        calltarget::{CallResolver, CallSignature, SlotInterfaces},
        decoder::{Instruction, InstructionIterator},
        operand::Operand,
        semantics::OpcodeSemantics,
        stackeffect::{Pop, PrSource},
        stacksim::{Cut, InstructionStack, ProcedureStack, StackValue},
    },
    project::MethodEntry,
};

use crate::common::{fixture, projects};

/// What the simulation of all procedures found.
#[derive(Default)]
struct Report {
    procedures: usize,
    instructions: usize,
    /// Instructions some path reaches.
    reached: usize,
    /// Paths cut at a call of unknown arity, by mnemonic.
    unresolved: BTreeMap<String, usize>,
    /// x87 results of unknown callees, settled by the next instruction.
    inferred: usize,
    /// Procedures with code reached at more than one GoSub depth, and
    /// `OnGosub` sites.
    shared_gosub_procedures: usize,
    on_gosub_sites: usize,
    /// Instructions paths reach with different Pr sources.
    pr_conflicts: usize,
    /// Statement boundaries (`LargeBos`) reached, and those with values on
    /// the stack.
    boundaries: usize,
    boundary_failures: Vec<String>,
    /// Procedure exits reached, and those with values on a stack.
    exits: usize,
    exit_failures: Vec<String>,
    /// Pops that found no value, a value of another width, or split one.
    pop_failures: Vec<String>,
    /// Jump targets the paths reach with different stacks.
    merge_failures: Vec<String>,
}

impl Report {
    fn failures(&self) -> usize {
        self.boundary_failures.len()
            + self.exit_failures.len()
            + self.pop_failures.len()
            + self.merge_failures.len()
    }

    fn summary(&self) -> String {
        let mut text = String::new();
        let unresolved: usize = self.unresolved.values().sum();
        writeln!(
            text,
            "{} procedures, {} instructions ({} reached); {} statement boundaries, {} exits; \
             {} paths cut at calls of unknown arity {:?}; {} x87 results inferred; \
             {} procedures with GoSub code reached at two depths; {} OnGosub sites; \
             {} instructions reached with two Pr sources",
            self.procedures,
            self.instructions,
            self.reached,
            self.boundaries,
            self.exits,
            unresolved,
            self.unresolved,
            self.inferred,
            self.shared_gosub_procedures,
            self.on_gosub_sites,
            self.pr_conflicts
        )
        .unwrap();
        for (what, list) in [
            ("pop", &self.pop_failures),
            ("merge", &self.merge_failures),
            ("boundary", &self.boundary_failures),
            ("exit", &self.exit_failures),
        ] {
            writeln!(text, "{what} failures: {}", list.len()).unwrap();
            for line in list.iter().take(40) {
                writeln!(text, "  {line}").unwrap();
            }
        }
        text
    }

    /// Checks one simulated procedure.
    fn check(&mut self, label: &str, instructions: &[Instruction], stack: &ProcedureStack) {
        self.procedures += 1;
        self.instructions += instructions.len();
        self.shared_gosub_procedures += usize::from(!stack.shared_gosub_code.is_empty());
        self.pr_conflicts += stack.pr_conflicts.len();
        self.on_gosub_sites += instructions
            .iter()
            .filter(|i| {
                matches!(i.info.semantics, OpcodeSemantics::GoSub)
                    && i.operands
                        .iter()
                        .flatten()
                        .any(|o| matches!(o, Operand::JumpTable { .. }))
            })
            .count();
        for conflict in &stack.merge_conflicts {
            let insn = &instructions[conflict.index];
            self.merge_failures.push(format!(
                "{label} {:04x} {}: {:?} vs {:?}",
                insn.offset, insn.info.mnemonic, conflict.first, conflict.other
            ));
        }
        for (insn, record) in instructions.iter().zip(&stack.instructions) {
            let here = format!("{label} {:04x} {}", insn.offset, insn.info.mnemonic);
            match record {
                InstructionStack::Unreached => {}
                InstructionStack::Cut { reason, .. } => {
                    self.reached += 1;
                    match reason {
                        Cut::UnknownCallee(_) => {
                            *self
                                .unresolved
                                .entry(insn.info.mnemonic.to_string())
                                .or_default() += 1;
                        }
                        Cut::Pop(failure) => self.pop_failures.push(format!("{here}: {failure:?}")),
                    }
                }
                InstructionStack::Reached { entry, effect, .. } => {
                    self.reached += 1;
                    self.inferred += usize::from(effect.x87_inferred);
                    if insn.is_bos() {
                        self.boundaries += 1;
                        if !entry.statement_values().is_empty() {
                            self.boundary_failures.push(format!("{here}: {entry:?}"));
                        }
                    }
                    // ExitProcR4 / ExitProcR8 load the result from the frame.
                    if matches!(insn.info.semantics, OpcodeSemantics::Return) {
                        self.exits += 1;
                        if !entry.eval.is_empty() || entry.x87 != 0 {
                            self.exit_failures.push(format!("{here}: {entry:?}"));
                        }
                    }
                }
            }
        }
    }
}

/// Replaces the signature the resolver found for the call at an
/// instruction of a procedure (by its label).
type Perturb =
    dyn Fn(&str, &Instruction, Option<CallSignature<'static>>) -> Option<CallSignature<'static>>;

/// The resolver of one procedure: a call's signature from the instruction
/// and where the path last loaded Pr.
type Resolve<'a> = dyn Fn(&Instruction, Option<&PrSource>) -> Option<CallSignature<'static>> + 'a;

/// Visits every P-Code procedure of every fixture with its label, its
/// instructions, its P-Code and the resolver through its frame slots'
/// interfaces, which a first simulation infers.
fn each_procedure(mut visit: impl FnMut(&str, &[Instruction], &[u8], &Resolve<'_>)) {
    for name in &projects() {
        let bytes: &'static [u8] = Box::leak(fs::read(fixture(name)).unwrap().into_boxed_slice());
        let project: &'static VbProject<'static> =
            Box::leak(Box::new(VbProject::from_bytes(bytes).unwrap()));
        let resolver = CallResolver::new(project).unwrap();
        for (object_index, object) in project.objects().unwrap().enumerate() {
            let object = object.unwrap();
            let object_index = u16::try_from(object_index).unwrap();
            let object_name = object.name().unwrap_or_default().to_string();
            for (index, entry) in object.methods().unwrap().enumerate() {
                let Ok(MethodEntry::PCode(method)) = entry else {
                    continue;
                };
                let label = format!("{name} {object_name}#{index}");
                let instructions: Vec<Instruction> = method
                    .instructions()
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let first =
                    ProcedureStack::simulate(&instructions, method.pcode_bytes(), &|insn, pr| {
                        resolver.resolve_with_pr(object_index, insn, pr)
                    });
                let slots = SlotInterfaces::infer(&resolver, object_index, &instructions, &first);
                visit(
                    &label,
                    &instructions,
                    method.pcode_bytes(),
                    &|insn: &Instruction, pr: Option<&PrSource>| {
                        resolver.resolve_with_slots(object_index, insn, pr, &slots)
                    },
                );
            }
        }
    }
}

/// Simulates every procedure of every fixture; `perturb` may replace the
/// signature of a call (the control).
fn simulate_all(perturb: &Perturb) -> Report {
    let mut report = Report::default();
    each_procedure(|label, instructions, code, resolve| {
        let stack = ProcedureStack::simulate(instructions, code, &|insn, pr| {
            perturb(label, insn, resolve(insn, pr))
        });
        report.check(label, instructions, &stack);
    });
    report
}

/// **The hypothesis**: with the table's effects and the resolver's call
/// signatures, every pop finds values of the widths it expects, every jump
/// target is reached with one stack, and the evaluation stack is empty at
/// every statement boundary and every exit, but for the `GoSub` return
/// positions.
#[test]
fn stack_balances_over_every_procedure() {
    let report = simulate_all(&|_, _, call| call);
    println!("{}", report.summary());
    assert!(report.procedures > 100, "{}", report.summary());
    assert_eq!(report.failures(), 0, "{}", report.summary());
}

/// **The control**: one call whose arity is known, given one argument too
/// few, must break the balance.
#[test]
fn a_wrong_arity_breaks_the_balance() {
    let report = simulate_all(&|label, insn, call| {
        let mut call = call?;
        if label == "types Program#3" && insn.offset == 0x000F {
            let widths = call.arg_widths.as_mut()?;
            widths.pop();
            call.arg_slots = Some(widths.iter().map(|&w| u16::from(w)).sum());
        }
        Some(call)
    });
    assert!(
        report
            .exit_failures
            .iter()
            .any(|f| f.starts_with("types Program#3 ")),
        "{}",
        report.summary()
    );
}

/// **A count nobody states is settled as the callee's signature states
/// it.** Every call whose signature the resolver finds is simulated again
/// with that signature hidden, one call at a time, as a host without the
/// callee's type library sees it: where the procedure settles the count
/// ([`ProcedureStack::inferred_arities`]), the call pops the values its
/// signature pops. In a procedure whose other calls the resolver all knows,
/// every hidden count settles.
#[test]
fn a_hidden_signature_is_settled_as_stated() {
    let (mut calls, mut settled) = (0_usize, 0_usize);
    let mut wrong = Vec::new();
    each_procedure(|label, instructions, code, resolve| {
        let known = ProcedureStack::simulate(instructions, code, resolve);
        // A procedure with a count of its own nobody states is left out:
        // two unknown counts on one path can balance in two ways.
        if !known.is_complete() || !known.inferred_arities.is_empty() {
            return;
        }
        for (index, insn) in instructions.iter().enumerate() {
            let InstructionStack::Reached { effect, .. } = &known.instructions[index] else {
                continue;
            };
            if !insn.stack_effect(None).popped.contains(&Pop::Unknown) {
                continue;
            }
            calls += 1;
            let hidden = ProcedureStack::simulate(instructions, code, &|other, pr| {
                (other.offset != insn.offset)
                    .then(|| resolve(other, pr))
                    .flatten()
            });
            if !hidden.inferred_arities.contains(&index) {
                continue;
            }
            settled += 1;
            match &hidden.instructions[index] {
                InstructionStack::Reached {
                    effect: inferred, ..
                } if inferred.popped == effect.popped => {}
                other => wrong.push(format!(
                    "{label} {:04x} {}: {:?} settled as {other:?}",
                    insn.offset, insn.info.mnemonic, effect.popped
                )),
            }
        }
    });
    println!("{settled} of {calls} hidden counts settled");
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(calls > 100, "{calls} calls");
    assert_eq!(settled, calls, "{settled} of {calls} settled");
}

/// **The coverage census**: how many times each opcode occurs across the
/// fixtures.
#[test]
fn coverage_census() {
    let mut counts: BTreeMap<(u8, u8), (usize, &'static str)> = BTreeMap::new();
    for name in &projects() {
        let bytes = fs::read(fixture(name)).unwrap();
        let project = VbProject::from_bytes(&bytes).unwrap();
        for object in project.objects().unwrap() {
            for entry in object.unwrap().methods().unwrap() {
                let Ok(MethodEntry::PCode(method)) = entry else {
                    continue;
                };
                for insn in method.instructions().unwrap().flatten() {
                    let entry = counts
                        .entry((insn.info.table as u8, insn.info.index))
                        .or_insert((0, insn.info.mnemonic));
                    entry.0 += 1;
                }
            }
        }
    }
    let tables: BTreeSet<u8> = counts.keys().map(|&(t, _)| t).collect();
    let mut text = String::new();
    for table in tables {
        let row: Vec<String> = counts
            .iter()
            .filter(|((t, _), _)| *t == table)
            .map(|((_, op), (n, m))| format!("{op:02x} {m} {n}"))
            .collect();
        writeln!(text, "table {table}: {}", row.join(", ")).unwrap();
    }
    println!("{} distinct opcodes\n{text}", counts.len());
    assert!(
        counts.len() >= 600,
        "the fixtures cover {} opcodes",
        counts.len()
    );
}

/// **`PopTmpLdAd8` pops one 2-slot value (Currency/Date/Double) and pushes
/// the frame temporary's 1-slot address**, in both its primary (`0x30`) and
/// Lead2 (`0xFD 0xC5`) encodings.
#[test]
fn pop_tmp_ld_ad8_pops_two_slot_value() {
    for code in [
        // LitCy 0; PopTmpLdAd8 [ebp-0x20]; ExitProc
        [0xF6, 0, 0, 0, 0, 0, 0, 0, 0, 0x30, 0xE0, 0xFF, 0x14].as_slice(),
        // LitCy 0; Lead2 PopTmpLdAd8 [ebp-0x20]; ExitProc
        [0xF6, 0, 0, 0, 0, 0, 0, 0, 0, 0xFD, 0xC5, 0xE0, 0xFF, 0x14].as_slice(),
    ] {
        let len = u16::try_from(code.len()).unwrap();
        let instructions: Vec<Instruction> = InstructionIterator::new(code, len)
            .collect::<Result<_, _>>()
            .unwrap();
        let stack = ProcedureStack::simulate(&instructions, code, &|_, _| None);
        assert!(stack.is_complete(), "PopTmpLdAd8 cut: {stack:#?}");
        match &stack.instructions[2] {
            InstructionStack::Reached { entry, .. } => {
                assert_eq!(entry.eval, vec![StackValue::Eval(1)]);
            }
            other => panic!("expected ExitProc reached with temp address, got {other:?}"),
        }
    }
}

/// **Every procedure in `vtable.exe` settles completely without `Raw.tlb`,
/// inferring the exact COM argument slot count for all 17 `IRaw` vtable calls.**
#[test]
fn vtable_procedures_settle_without_typelib() {
    let mut saw_vtable = false;
    each_procedure(|label, instructions, code, resolve| {
        if !label.starts_with("vtable ") {
            return;
        }
        let stack = ProcedureStack::simulate(instructions, code, resolve);
        assert!(stack.is_complete(), "{label} did not settle: {stack:#?}");
        if label == "vtable Program#13" {
            saw_vtable = true;
            // Ground-truth popped slot counts for every IRaw vtable call in
            // Program.Vtable (compiled against Raw.odl):
            //   GetByte(0), GetShort(0), GetLong(0), GetSingle(0), GetDouble(0),
            //   GetDate(0), GetCurrency(1 hidden ptr), GetString(0), GetBool(0),
            //   GetVariant(1 hidden ptr), GetUnknown(0), GetSelf(0),
            //   Put(1+2+1=4), Combine(1+1+1+2=5), Checked(1+1=2),
            //   GetSelf(0), GetDouble(0).
            let expected_slots: &[(u16, u32)] = &[
                (0x000a, 0),
                (0x0013, 0),
                (0x001b, 0),
                (0x0026, 0),
                (0x002f, 0),
                (0x0038, 0),
                (0x0050, 1),
                (0x0063, 0),
                (0x006c, 0),
                (0x0082, 1),
                (0x0090, 0),
                (0x00a2, 0),
                (0x00bc, 4),
                (0x00dc, 5),
                (0x00ed, 2),
                (0x0105, 0),
                (0x010e, 0),
            ];
            let actual: Vec<(u16, u32)> = instructions
                .iter()
                .zip(&stack.instructions)
                .filter(|(insn, _)| insn.info.mnemonic.starts_with("VCall"))
                .map(|(insn, rec)| {
                    let InstructionStack::Reached { effect, .. } = rec else {
                        panic!("VCall at {:04x} not reached: {rec:?}", insn.offset);
                    };
                    let slots: u32 = effect.popped.iter().map(StackValue::slots).sum();
                    (insn.offset, slots)
                })
                .collect();
            assert_eq!(actual, expected_slots);
        }
    });
    assert!(saw_vtable, "vtable Program#13 fixture was not simulated");
}
