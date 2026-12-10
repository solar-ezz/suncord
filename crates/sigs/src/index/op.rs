//! One instruction vocabulary for every ISA Discord ships, so a locator can
//! read a function's calls, address loads and field accesses without knowing
//! whether it runs on x86-64, arm64 or Thumb-2.

use phoenix_hook::{
   arm64::{
      self,
      Insn,
   },
   image::{
      Format,
      Image,
   },
};

/// The instruction set of an image's code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isa {
   /// Windows and Linux Desktop. Win64 when `pdata` is set, System V otherwise.
   #[cfg(desktop_locators)]
   X86_64 { win64: bool },
   /// macOS Desktop, iOS and Android arm64-v8a.
   Aarch64,
   /// Android armeabi-v7a.
   Thumb2,
}

/// A general-purpose register, numbered as its ISA encodes it: `rax` 0 to
/// `r15` 15 on x86-64, `x0` to `x30` on arm64 with 31 for `sp`/`xzr`, `r0` to
/// `r15` on Thumb-2.
pub type Reg = u8;

impl Isa {
   /// The ISA of the code this process runs.
   #[cfg(target_arch = "x86_64")]
   pub const HOST: Self = Self::X86_64 {
      win64: cfg!(windows),
   };
   #[cfg(target_arch = "aarch64")]
   pub const HOST: Self = Self::Aarch64;
   #[cfg(target_arch = "arm")]
   pub const HOST: Self = Self::Thumb2;

   /// The register integer argument `index` arrives in, the hidden return
   /// pointer not counted.
   #[must_use]
   pub const fn arg(self, index: usize) -> Option<Reg> {
      #[cfg(desktop_locators)]
      const SYSV: [Reg; 6] = [7, 6, 2, 1, 8, 9];
      #[cfg(desktop_locators)]
      const WIN64: [Reg; 4] = [1, 2, 8, 9];
      let table: &[Reg] = match self {
         #[cfg(desktop_locators)]
         Self::X86_64 { win64: true } => &WIN64,
         #[cfg(desktop_locators)]
         Self::X86_64 { win64: false } => &SYSV,
         Self::Aarch64 => &[0, 1, 2, 3, 4, 5, 6, 7],
         Self::Thumb2 => &[0, 1, 2, 3],
      };
      if index < table.len() {
         Some(table[index])
      } else {
         None
      }
   }

   /// The register a function returning through a slot receives it in: `x8`
   /// on arm64, the first argument elsewhere.
   #[must_use]
   pub const fn slot(self) -> Option<Reg> {
      if matches!(self, Self::Aarch64) { Some(8) } else { self.arg(0) }
   }

   /// The register argument `index` of a function returning through a slot
   /// arrives in, past the slot where it takes an argument register.
   #[must_use]
   pub const fn slot_arg(self, index: usize) -> Option<Reg> {
      if matches!(self, Self::Aarch64) { self.arg(index) } else { self.arg(index + 1) }
   }

   /// The register that reads as zero where an instruction takes a value:
   /// `xzr` on arm64, whose number is `sp`'s as a base.
   #[must_use]
   pub const fn zero(self) -> Option<Reg> {
      if matches!(self, Self::Aarch64) { Some(31) } else { None }
   }

   /// Whether a store of `value` stores zero.
   #[must_use]
   pub fn is_zero(self, value: Value) -> bool {
      match value {
         Value::Imm(imm) => imm == 0,
         Value::Reg(reg) => self.zero() == Some(reg),
      }
   }

   /// The stack pointer.
   #[must_use]
   pub const fn sp(self) -> Reg {
      match self {
         #[cfg(desktop_locators)]
         Self::X86_64 { .. } => 4,
         Self::Aarch64 => 31,
         Self::Thumb2 => 13,
      }
   }

   /// The registers a call may change, a bit per [`Reg`].
   #[must_use]
   pub const fn caller_saved(self) -> u32 {
      match self {
         // rax, rcx, rdx, rsi, rdi, r8 to r11.
         #[cfg(desktop_locators)]
         Self::X86_64 { win64: false } => 0x0FC7,
         // rax, rcx, rdx, r8 to r11.
         #[cfg(desktop_locators)]
         Self::X86_64 { win64: true } => 0x0F07,
         // x0 to x18 and the link register.
         Self::Aarch64 => 0x4007_FFFF,
         // r0 to r3, r12 and the link register.
         Self::Thumb2 => 0x500F,
      }
   }

   /// The register a function returns an integer in.
   #[must_use]
   pub const fn ret(self) -> Reg {
      0
   }

   /// The register the hidden pointer to a large return value arrives in.
   #[must_use]
   pub const fn sret(self) -> Reg {
      match self {
         #[cfg(desktop_locators)]
         Self::X86_64 { win64: true } => 1,
         #[cfg(desktop_locators)]
         Self::X86_64 { win64: false } => 7,
         Self::Aarch64 => 8,
         Self::Thumb2 => 0,
      }
   }
}

/// One instruction, reduced to what locators branch on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
   /// A direct call, or `call [rip + slot]` through a pointer to code.
   Call(usize),
   /// An unconditional direct jump, a tail call when it leaves the function.
   Jump(usize),
   Branch(usize),
   /// `reg = target`, from `lea`, `adrp`+`add`, `adr` or `movw`+`movt`.
   Addr {
      reg:    Reg,
      target: usize,
   },
   /// `reg = base + offset`, from `lea` or `add`, taking a field's address.
   Offset {
      reg:    Reg,
      base:   Reg,
      offset: isize,
   },
   /// `reg = [base + offset]`, `size` bytes.
   Load {
      reg:    Reg,
      base:   Reg,
      offset: isize,
      size:   u8,
   },
   /// `reg = [base + index * scale + offset]`, `size` bytes, where the field
   /// offset or array index sits in a register.
   LoadIndexed {
      reg:    Reg,
      base:   Reg,
      index:  Reg,
      scale:  u8,
      offset: isize,
      size:   u8,
   },
   /// `[base + offset] = value`, `size` bytes.
   Store {
      value:  Value,
      base:   Reg,
      offset: isize,
      size:   u8,
   },
   /// `regs = [base + offset]`, two `size`-byte registers from consecutive
   /// slots, `ldp` or `ldrd`.
   LoadPair {
      regs:   [Reg; 2],
      base:   Reg,
      offset: isize,
      size:   u8,
   },
   /// `[base + offset] = values`, `stp` or `strd`.
   StorePair {
      values: [Reg; 2],
      base:   Reg,
      offset: isize,
      size:   u8,
   },
   /// A load from or store to a fixed address, `[rip + d]` or `adrp`+`ldr`.
   Global {
      target: usize,
      store:  bool,
   },
   /// `reg = imm`.
   Imm {
      reg:   Reg,
      value: u64,
   },
   /// `dst = src`.
   Move {
      dst: Reg,
      src: Reg,
   },
   /// `cmp reg, imm`.
   Cmp {
      reg:   Reg,
      value: u64,
   },
   /// `cmp [base + offset], imm`, `size` bytes, a field tested in place.
   CmpMem {
      base:   Reg,
      offset: isize,
      size:   u8,
      value:  u64,
   },
   /// `test [base + offset], imm`, `size` bytes, a bit or bool tested in place.
   TestMem {
      base:   Reg,
      offset: isize,
      size:   u8,
      value:  u64,
   },
   /// An atomic access of `[base + offset]`: a `lock` prefix, an exclusive or
   /// acquire load or store, or a CAS.
   Atomic {
      base:   Reg,
      offset: isize,
   },
   Ret,
   Other,
}

impl Op {
   /// The register a store or pair store writes at `offset`, with the store's
   /// size, `(reg, offset, size)`.
   #[must_use]
   pub const fn stored_reg(self) -> Option<(Reg, isize, u8)> {
      match self {
         Self::Store {
            value: Value::Reg(reg),
            offset,
            size,
            ..
         }
         | Self::StorePair {
            values: [reg, _],
            offset,
            size,
            ..
         } => Some((reg, offset, size)),
         _ => None,
      }
   }

   /// This op with accesses through `from` made through `to` instead, `by`
   /// bytes further on.
   #[cfg(desktop_locators)]
   pub(crate) const fn rebased(mut self, from: Reg, to: Reg, by: isize) -> Self {
      if let Self::Offset { base, offset, .. }
      | Self::Load { base, offset, .. }
      | Self::LoadIndexed { base, offset, .. }
      | Self::Store { base, offset, .. }
      | Self::LoadPair { base, offset, .. }
      | Self::StorePair { base, offset, .. }
      | Self::CmpMem { base, offset, .. }
      | Self::TestMem { base, offset, .. }
      | Self::Atomic { base, offset } = &mut self
         && *base == from
      {
         let Some(rebased) = offset.checked_add(by) else {
            return Self::Other;
         };
         *base = to;
         *offset = rebased;
      }
      self
   }
}

/// What a store writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
   Reg(Reg),
   Imm(u64),
}

/// Memory write effect of an instruction for spill and alias tracking.
///
/// Covers stores that lower to [`Op::Store`], [`Op::StorePair`],
/// [`Op::Atomic`], or [`Op::Other`] (such as SIMD stores, indexed stores,
/// read-modify-write instructions, and `push`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemWrite {
   /// No memory write, or a static global store disjoint from stack frames.
   #[default]
   None,
   /// Writes `size` bytes at `[base + offset]`.
   Base {
      base:   Reg,
      offset: isize,
      size:   u8,
   },
   /// Writes memory whose effective address or byte span cannot be bounded as
   /// `[base + offset]`.
   Unknown,
}

impl MemWrite {
   #[cfg(desktop_locators)]
   const fn rebased(self, from: Reg, to: Reg, by: isize) -> Self {
      match self {
         Self::Base { base, offset, size } if base == from => {
            if let Some(rebased) = offset.checked_add(by) {
               Self::Base {
                  base: to,
                  offset: rebased,
                  size,
               }
            } else {
               Self::Unknown
            }
         },
         other => other,
      }
   }
}

/// An instruction at its address, with the ISA's own decoding for the picks a
/// shared [`Op`] cannot express.
#[derive(Clone, Copy, Debug)]
pub struct Step {
   pub at:        usize,
   pub len:       u8,
   pub op:        Op,
   /// The base register a pre- or post-indexed access, `push` or `pop` moves
   /// after it, and by how much.
   pub writeback: Option<(Reg, isize)>,
   /// Every general-purpose register the instruction writes, a bit per
   /// [`Reg`], whatever `op` it lowered to. The stack pointer's modeled moves
   /// are in `writeback`; unmodeled stack-pointer writes set `1 << sp`.
   pub writes:    u32,
   /// Typed memory write effect for spill and alias invalidation.
   pub mem_write: MemWrite,
   /// Whether an integer move or address offset wrote less than a full pointer
   /// width (such as 32-bit `lea ecx, [rdx+0x40]` or `mov ecx, edx` on x86-64,
   /// or `w`-register `add`/`mov` on arm64).
   pub narrow:    bool,
   pub native:    Native,
}

#[derive(Clone, Copy, Debug)]
pub enum Native {
   #[cfg(desktop_locators)]
   X86(iced_x86::Mnemonic),
   Arm64(Insn),
   Thumb(u32),
}

/// Decodes `[start, end)` of `image`, which holds `isa` code.
pub fn decode(image: &Image<'_>, isa: Isa, start: usize, end: usize) -> Vec<Step> {
   decode_head(image, isa, start, end, usize::MAX)
}

/// Decodes `[start, end)` of `image` without linearly rebasing x86-64 `rbp`
/// frame accesses onto `rsp`, so CFG-aware analyses can resolve stack slots
/// against the exact frame pointer state on each reachable path.
pub fn decode_unrebased(image: &Image<'_>, isa: Isa, start: usize, end: usize) -> Vec<Step> {
   let mut steps = Vec::new();
   decode_into_with_rebase(image, isa, start, end, usize::MAX, true, false, &mut steps);
   steps
}

/// Decodes at most `limit` instructions of `[start, end)`.
pub fn decode_head(image: &Image<'_>, isa: Isa, start: usize, end: usize, limit: usize) -> Vec<Step> {
   let mut steps = Vec::new();
   decode_into(image, isa, start, end, limit, true, &mut steps);
   steps
}

/// [`decode_head`] into `steps`, replacing what it held. x86 steps skip the
/// register writes, most of a decode's cost, unless `registers` is set.
///
/// Passes over every function reuse one buffer per thread, since Discord runs
/// with one malloc magazine and an allocation per function serializes cores.
pub(crate) fn decode_into(
   image: &Image<'_>,
   isa: Isa,
   start: usize,
   end: usize,
   limit: usize,
   registers: bool,
   steps: &mut Vec<Step>,
) {
   decode_into_with_rebase(image, isa, start, end, limit, registers, true, steps);
}

#[cfg_attr(
   not(desktop_locators),
   expect(
      unused_variables,
      reason = "only the x86 decoder skips register writes or rebases rbp frames"
   )
)]
#[expect(
   clippy::too_many_arguments,
   reason = "internal decode entry forwarding image, slice bounds, and x86 decoder flags"
)]
fn decode_into_with_rebase(
   image: &Image<'_>,
   isa: Isa,
   start: usize,
   end: usize,
   limit: usize,
   registers: bool,
   rebase_frame: bool,
   steps: &mut Vec<Step>,
) {
   steps.clear();
   let Some(code) = image.read(start, end.saturating_sub(start)) else {
      return;
   };
   match isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { .. } => x86(image, code, start, limit, registers, rebase_frame, steps),
      Isa::Aarch64 => {
         aarch64(
            image,
            &code[..code.len().min(limit.saturating_mul(4))],
            start,
            steps,
         );
         // PE calls reach many callees through a linker thunk, so steps name
         // the thunk's target.
         if image.format == Format::Pe {
            for step in steps.iter_mut() {
               if let Op::Call(target) | Op::Jump(target) = &mut step.op
                  && let Some(behind) = arm64::thunk_target(image, *target)
               {
                  *target = behind;
               }
            }
         }
      },
      Isa::Thumb2 => crate::index::thumb::decode(image, code, start, steps),
   }
   steps.truncate(limit);
}

#[cfg(desktop_locators)]
#[allow(
   clippy::too_many_lines,
   clippy::cast_possible_truncation,
   clippy::cast_possible_wrap,
   clippy::cast_sign_loss,
   reason = "one arm per instruction form, each value bounded by the encoding before the cast"
)]
fn x86(
   image: &Image<'_>,
   code: &[u8],
   ip: usize,
   limit: usize,
   registers: bool,
   rebase_frame: bool,
   steps: &mut Vec<Step>,
) {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      FlowControl,
      Instruction,
      InstructionInfoFactory,
      Mnemonic,
      OpAccess,
      OpKind,
      Register,
   };

   const SP: Reg = 4;
   const RBP: Reg = 5;

   let gpr = |register: Register| -> Option<Reg> {
      let full = register.full_register();
      (full.is_gpr64()).then(|| full.number() as Reg)
   };
   let addr = |value: u64| usize::try_from(value).ok();
   let mut decoder = Decoder::with_ip(64, code, ip as u64, DecoderOptions::NONE);
   let mut instruction = Instruction::default();
   let mut info = InstructionInfoFactory::new();
   // x86 instructions average about four bytes.
   steps.reserve(limit.min(code.len() / 4 + 1));
   // The immediate the previous instruction pushed: `push 1; pop rsi` is how
   // ELF builds load small constants.
   let mut pushed = None;
   // The frame size a Win64 prologue over a page loads for `__chkstk`, `mov
   // eax, size; call __chkstk; sub rsp, rax`.
   let mut probe = None::<isize>;
   let mut forward_targets = Vec::<usize>::new();
   // macOS keeps `push rbp; mov rbp, rsp` frames and addresses locals off
   // `rbp`, which Linux and Windows address off `rsp`. While the frame holds,
   // `(rbp - rsp, rbp - rsp once the prologue ends)` turns each `rbp` access
   // into the `rsp` one the other builds lower to.
   let mut frame = None::<(isize, Option<isize>)>;
   while steps.len() < limit && decoder.can_decode() {
      decoder.decode_out(&mut instruction);
      if instruction.is_invalid() {
         break;
      }
      let at = addr(instruction.ip()).unwrap_or(0);
      if probe.is_some() && forward_targets.contains(&at) {
         probe = None;
      }
      let size = |kind: u32| kind.min(8) as u8;
      let mem_size = instruction.memory_size().size() as u32;
      let rip_target = instruction
         .is_ip_rel_memory_operand()
         .then(|| addr(instruction.ip_rel_memory_address()))
         .flatten();
      let branch = addr(instruction.near_branch_target()).filter(|&target| target != 0);
      let op = match (instruction.flow_control(), instruction.mnemonic()) {
         (FlowControl::Call | FlowControl::IndirectCall, _) => {
            branch
               .or_else(|| rip_target.and_then(|slot| image.read_usize(slot)))
               .filter(|&callee| image.is_code(callee))
               .map_or(Op::Other, Op::Call)
         },
         (FlowControl::UnconditionalBranch, _) => branch.map_or(Op::Other, Op::Jump),
         (FlowControl::IndirectBranch, _) => {
            rip_target
               .and_then(|slot| image.read_usize(slot))
               .filter(|&callee| image.is_code(callee))
               .map_or(Op::Other, Op::Jump)
         },
         (FlowControl::ConditionalBranch, _) => branch.map_or(Op::Other, Op::Branch),
         (FlowControl::Return, _) => Op::Ret,
         (_, Mnemonic::Lea) => {
            let base = gpr(instruction.memory_base())
               .filter(|_| instruction.memory_index() == Register::None);
            match (gpr(instruction.op0_register()), rip_target, base) {
               (Some(reg), Some(target), _) => Op::Addr { reg, target },
               (Some(reg), None, Some(base)) => {
                  Op::Offset {
                     reg,
                     base,
                     offset: instruction.memory_displacement64().cast_signed() as isize,
                  }
               },
               _ => Op::Other,
            }
         },
         (_, Mnemonic::Add)
            if instruction.op0_kind() == OpKind::Register
               && matches!(
                  instruction.op1_kind(),
                  OpKind::Immediate8
                     | OpKind::Immediate8to64
                     | OpKind::Immediate32
                     | OpKind::Immediate8to32
                     | OpKind::Immediate32to64
                     | OpKind::Immediate16
               ) =>
         {
            gpr(instruction.op0_register())
               .filter(|&reg| reg != 4)
               .map_or(Op::Other, |reg| {
                  Op::Offset {
                     reg,
                     base: reg,
                     offset: instruction.immediate(1).cast_signed() as isize,
                  }
               })
         },
         (_, Mnemonic::Mov | Mnemonic::Movzx | Mnemonic::Movsx | Mnemonic::Movsxd) => {
            let base = gpr(instruction.memory_base());
            let offset = instruction.memory_displacement64().cast_signed() as isize;
            match (instruction.op0_kind(), instruction.op1_kind()) {
               (OpKind::Register, OpKind::Memory) => {
                  match (gpr(instruction.op0_register()), rip_target, base) {
                     (_, Some(target), _) => {
                        Op::Global {
                           target,
                           store: false,
                        }
                     },
                     (Some(reg), None, Some(base))
                        if instruction.memory_base().is_gpr64()
                           && instruction.segment_prefix() == Register::None =>
                     {
                        gpr(instruction.memory_index()).map_or_else(
                           || {
                              Op::Load {
                                 reg,
                                 base,
                                 offset,
                                 size: size(mem_size),
                              }
                           },
                           |index| {
                              Op::LoadIndexed {
                                 reg,
                                 base,
                                 index,
                                 scale: instruction.memory_index_scale() as u8,
                                 offset,
                                 size: size(mem_size),
                              }
                           },
                        )
                     },
                     _ => Op::Other,
                  }
               },
               (OpKind::Memory, kind) => {
                  let value = match kind {
                     OpKind::Register => gpr(instruction.op1_register()).map(Value::Reg),
                     _ => Some(Value::Imm(instruction.immediate(1))),
                  };
                  match (rip_target, base, value) {
                     (Some(target), ..) => {
                        Op::Global {
                           target,
                           store: true,
                        }
                     },
                     (None, Some(base), Some(value))
                        if instruction.memory_index() == Register::None
                           && instruction.memory_base().is_gpr64()
                           && instruction.segment_prefix() == Register::None =>
                     {
                        Op::Store {
                           value,
                           base,
                           offset,
                           size: size(mem_size),
                        }
                     },
                     _ => Op::Other,
                  }
               },
               (OpKind::Register, OpKind::Register) => {
                  match (
                     gpr(instruction.op0_register()),
                     gpr(instruction.op1_register()),
                  ) {
                     (Some(dst), Some(src)) => Op::Move { dst, src },
                     _ => Op::Other,
                  }
               },
               (OpKind::Register, _) => {
                  gpr(instruction.op0_register()).map_or(Op::Other, |reg| {
                     Op::Imm {
                        reg,
                        value: instruction.immediate(1),
                     }
                  })
               },
               _ => Op::Other,
            }
         },
         _ if instruction.has_lock_prefix() && instruction.memory_index() == Register::None => {
            gpr(instruction.memory_base()).map_or(Op::Other, |base| {
               Op::Atomic {
                  base,
                  offset: instruction.memory_displacement64().cast_signed() as isize,
               }
            })
         },
         (_, Mnemonic::Cmp | Mnemonic::Test)
            if instruction.op0_kind() == OpKind::Memory
               && rip_target.is_none()
               && instruction.memory_index() == Register::None =>
         {
            match (gpr(instruction.memory_base()), instruction.op1_kind()) {
               (
                  Some(base),
                  OpKind::Immediate8
                  | OpKind::Immediate8to64
                  | OpKind::Immediate32
                  | OpKind::Immediate8to32
                  | OpKind::Immediate32to64
                  | OpKind::Immediate16,
               ) => {
                  let op = if instruction.mnemonic() == Mnemonic::Cmp {
                     |base, offset, size, value| Op::CmpMem { base, offset, size, value }
                  } else {
                     |base, offset, size, value| Op::TestMem { base, offset, size, value }
                  };
                  op(
                     base,
                     instruction.memory_displacement64().cast_signed() as isize,
                     size(mem_size),
                     instruction.immediate(1),
                  )
               },
               _ => Op::Other,
            }
         },
         (_, Mnemonic::Cmp) if instruction.op0_kind() == OpKind::Register => {
            match (gpr(instruction.op0_register()), instruction.op1_kind()) {
               (
                  Some(reg),
                  OpKind::Immediate8
                  | OpKind::Immediate8to64
                  | OpKind::Immediate32
                  | OpKind::Immediate8to32
                  | OpKind::Immediate32to64
                  | OpKind::Immediate16,
               ) => {
                  Op::Cmp {
                     reg,
                     value: instruction.immediate(1),
                  }
               },
               _ => Op::Other,
            }
         },
         (_, Mnemonic::Xor)
            if instruction.op0_kind() == OpKind::Register
               && instruction.op1_kind() == OpKind::Register
               && instruction.op0_register() == instruction.op1_register() =>
         {
            gpr(instruction.op0_register()).map_or(Op::Other, |reg| Op::Imm { reg, value: 0 })
         },
         (_, Mnemonic::Pop) if instruction.op0_kind() == OpKind::Register => {
            match (gpr(instruction.op0_register()), pushed) {
               (Some(reg), Some(value)) => Op::Imm { reg, value },
               _ => Op::Other,
            }
         },
         _ => {
            rip_target.map_or(Op::Other, |target| {
               Op::Global {
                  target,
                  store: false,
               }
            })
         },
      };
      let moves_sp = instruction.op_count() == 2
         && instruction.op0_register() == Register::RSP
         && !matches!(instruction.op1_kind(), OpKind::Register | OpKind::Memory);
      let stack_delta = instruction.stack_pointer_increment() as isize;
      let writeback = match instruction.mnemonic() {
         Mnemonic::Push | Mnemonic::Pushfq | Mnemonic::Pushf if stack_delta < 0 => {
            Some((SP, stack_delta))
         },
         Mnemonic::Pop | Mnemonic::Popfq | Mnemonic::Popf
            if stack_delta > 0
               && !(instruction.mnemonic() == Mnemonic::Pop
                  && instruction.op0_kind() == OpKind::Register
                  && instruction.op0_register().full_register() == Register::RSP) =>
         {
            Some((SP, stack_delta))
         },
         Mnemonic::Sub if moves_sp => {
            Some((SP, -(instruction.immediate(1).cast_signed() as isize)))
         },
         Mnemonic::Add if moves_sp => Some((SP, instruction.immediate(1).cast_signed() as isize)),
         Mnemonic::Sub
            if instruction.op0_register() == Register::RSP
               && instruction.op1_register() == Register::RAX =>
         {
            probe.map(|size: isize| (SP, -size))
         },
         _ => None,
      };
      let narrow = match op {
         Op::Offset { .. } => {
            !instruction.op0_register().is_gpr64()
               || (instruction.mnemonic() == Mnemonic::Lea && !instruction.memory_base().is_gpr64())
         },
         Op::Move { .. } => {
            instruction.mnemonic() != Mnemonic::Mov
               || !instruction.op0_register().is_gpr64()
               || !instruction.op1_register().is_gpr64()
         },
         Op::Imm { .. } => {
            instruction.op0_kind() == OpKind::Register
               && !instruction.op0_register().is_gpr64()
               && !instruction.op0_register().is_gpr32()
         },
         _ => false,
      };
      let sp_handled = writeback.is_some_and(|(reg, _)| reg == SP)
         || matches!(
            instruction.flow_control(),
            FlowControl::Call | FlowControl::IndirectCall | FlowControl::Return
         );
      let (writes, raw_mem_write) = if registers {
         let insn_info = info.info(&instruction);
         let writes = insn_info
            .used_registers()
            .iter()
            .filter(|used| {
               matches!(
                  used.access(),
                  OpAccess::Write
                     | OpAccess::CondWrite
                     | OpAccess::ReadWrite
                     | OpAccess::ReadCondWrite
               )
            })
            .filter_map(|used| gpr(used.register()))
            .filter(|&reg| reg != SP || !sp_handled)
            .fold(0, |writes, reg| writes | 1 << reg);
         let mem_write = if matches!(
            instruction.flow_control(),
            FlowControl::Call | FlowControl::IndirectCall | FlowControl::Return
         ) {
            MemWrite::None
         } else if matches!(
            instruction.mnemonic(),
            Mnemonic::Push | Mnemonic::Pushfq | Mnemonic::Pushf
         ) {
            u8::try_from(-stack_delta)
               .ok()
               .filter(|&size| size > 0)
               .map_or(MemWrite::Unknown, |size| {
                  MemWrite::Base {
                     base: SP,
                     offset: stack_delta,
                     size,
                  }
               })
         } else {
            let repeated = instruction.has_rep_prefix() || instruction.has_repne_prefix();
            let mut write = MemWrite::None;
            for used in insn_info.used_memory() {
               if !matches!(
                  used.access(),
                  OpAccess::Write
                     | OpAccess::CondWrite
                     | OpAccess::ReadWrite
                     | OpAccess::ReadCondWrite
               ) {
                  continue;
               }
               if !repeated
                  && used.index() == Register::None
                  && (used.base() == Register::RIP
                     || (rip_target.is_some()
                        && used.base() == Register::None
                        && !matches!(used.segment(), Register::FS | Register::GS)
                        && used.displacement() == instruction.ip_rel_memory_address()))
               {
                  continue;
               }
               if !repeated
                  && used.base() == Register::None
                  && used.index() == Register::None
                  && matches!(used.segment(), Register::FS | Register::GS)
               {
                  continue;
               }
               let next = if !repeated
                  && !matches!(used.segment(), Register::FS | Register::GS)
                  && used.index() == Register::None
                  && used.base().is_gpr64()
                  && let Some(base) = gpr(used.base())
                  && let Ok(size) = u8::try_from(used.memory_size().size())
                  && size > 0
               {
                  // iced-x86 already reports `pop [rsp+disp]` displacements
                  // relative to the pre-instruction RSP.
                  MemWrite::Base {
                     base,
                     offset: used.displacement().cast_signed() as isize,
                     size,
                  }
               } else {
                  MemWrite::Unknown
               };
               write = match write {
                  MemWrite::None => next,
                  _ => MemWrite::Unknown,
               };
            }
            write
         };
         (writes, mem_write)
      } else {
         (0, MemWrite::None)
      };
      if matches!(
         instruction.flow_control(),
         FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch
      ) && let Some(target) = branch
         && target > at
      {
         forward_targets.push(target);
      }
      if matches!(
         instruction.flow_control(),
         FlowControl::Call | FlowControl::IndirectCall
      ) {
         if probe.is_some()
            && !matches!(op, Op::Call(target) if x86_is_chkstk(image, target, None))
         {
            probe = None;
         }
      } else if matches!(
         instruction.flow_control(),
         FlowControl::UnconditionalBranch
            | FlowControl::IndirectBranch
            | FlowControl::ConditionalBranch
            | FlowControl::Return
      ) {
         probe = None;
      } else if instruction.mnemonic() == Mnemonic::Mov
         && instruction.op0_kind() == OpKind::Register
         && matches!(instruction.op0_register(), Register::EAX | Register::RAX)
         && let Op::Imm { value, .. } = op
      {
         probe = isize::try_from(value).ok().filter(|&size| size > 0);
      } else if probe.is_some() {
         let writes_rax = if registers {
            writes & 1 != 0
         } else {
            info.info(&instruction).used_registers().iter().any(|used| {
               matches!(
                  used.access(),
                  OpAccess::Write
                     | OpAccess::CondWrite
                     | OpAccess::ReadWrite
                     | OpAccess::ReadCondWrite
               ) && used.register().full_register() == Register::RAX
            })
         };
         if writes_rax {
            probe = None;
         }
      }
      pushed = (instruction.mnemonic() == Mnemonic::Push
         && stack_delta == -8
         && matches!(
            instruction.op0_kind(),
            OpKind::Immediate8to64 | OpKind::Immediate32to64
         ))
      .then(|| instruction.immediate(0));
      let opens = rebase_frame
         && op == (Op::Move { dst: RBP, src: SP })
         && !narrow
         && steps.len() == 1
         && image.read(steps[0].at, 1) == Some(&[0x55][..]);
      let lowered = op;
      let op = frame.map_or(op, |(depth, _)| op.rebased(RBP, SP, depth));
      let mem_write = frame.map_or(raw_mem_write, |(depth, _)| {
         raw_mem_write.rebased(RBP, SP, depth)
      });
      frame = match (opens, frame) {
         (true, _) => Some((0, None)),
         (false, None) => None,
         (false, Some((depth, body))) => {
            // A frame over a page probes it between two `sub rsp`s.
            let body = match (instruction.mnemonic(), writeback) {
               (Mnemonic::Sub, Some((SP, by))) => Some(depth - by),
               (Mnemonic::Push, _) => body,
               _ => body.or(Some(depth)),
            };
            let depth = match (writeback, lowered) {
               (Some((SP, by)), _) => Some(depth - by),
               (
                  _,
                  Op::Offset {
                     reg: SP,
                     base: RBP,
                     offset,
                  },
               ) if !narrow => Some(-offset),
               (_, Op::Move { dst: SP, src: RBP }) if !narrow => Some(0),
               _ if writes & (1 << SP) != 0
                  || (instruction.op0_kind() == OpKind::Register
                     && instruction.op0_register().full_register() == Register::RSP) =>
               {
                  None
               },
               _ => Some(depth),
            };
            match (op, depth) {
               (Op::Ret | Op::Jump(_), Some(depth)) => Some((body.unwrap_or(depth), body)),
               (_, depth) => depth.map(|depth| (depth, body)),
            }
         },
      };
      steps.push(Step {
         at,
         len: instruction.len() as u8,
         op,
         writeback,
         writes,
         mem_write,
         narrow,
         native: Native::X86(instruction.mnemonic()),
      });
   }
}

/// Whether `target` is a verified Windows x86-64 `__chkstk` helper (short leaf
/// routine reading `TEB.StackLimit` from `gs:[0x10]`, preserving all GPRs
/// except `rsp`/`r10`/`r11`, writing no vector/SIMD or other non-GPR registers,
/// probing only strictly below entry `rsp` or through the `gs:[0x10]` pointer,
/// and restoring `rsp` before returning).
#[cfg(desktop_locators)]
#[expect(
   clippy::too_many_lines,
   reason = "verifies leaf control flow, preserved GPR/SIMD registers, and exact RSP/TEB probe bounds"
)]
pub(crate) fn x86_is_chkstk(image: &Image<'_>, target: usize, max_len: Option<usize>) -> bool {
   use std::collections::HashMap;

   use iced_x86::{
      Decoder,
      DecoderOptions,
      FlowControl,
      InstructionInfoFactory,
      Mnemonic,
      OpAccess,
      OpKind,
      Register,
   };
   const MAX_INSNS: usize = 32;
   const MAX_BYTES: usize = 128;
   // All GPRs except RSP (4), R10 (10), and R11 (11).
   const PRESERVED_MASK: u32 = 0xF3EF;

   // Unwrap an optional single `jmp rel32` thunk.
   let (target, max_len) = if let Some(thunk) = image.read(target, 5)
      && thunk[0] == 0xE9
   {
      let jmp = Decoder::with_ip(64, thunk, target as u64, DecoderOptions::NONE).decode();
      if jmp.flow_control() == FlowControl::UnconditionalBranch
         && let Ok(dest) = usize::try_from(jmp.near_branch_target())
      {
         (dest, None)
      } else {
         (target, max_len)
      }
   } else {
      (target, max_len)
   };

   let bytes = if let Some(limit) = max_len {
      let Some(slice) = image.read(target, limit.min(MAX_BYTES)) else {
         return false;
      };
      slice
   } else {
      let Some(slice) = [128, 64, 32, 16]
         .into_iter()
         .find_map(|len| image.read(target, len))
      else {
         return false;
      };
      slice
   };

   let mut decoder = Decoder::with_ip(64, bytes, target as u64, DecoderOptions::NONE);
   let mut insns = Vec::new();
   let mut saw_ret = false;
   while decoder.can_decode() && insns.len() < MAX_INSNS {
      let insn = decoder.decode();
      if insn.is_invalid() {
         return false;
      }
      let is_ret = insn.mnemonic() == Mnemonic::Ret;
      insns.push(insn);
      if is_ret {
         saw_ret = true;
         break;
      }
   }
   if !saw_ret || insns.is_empty() {
      return false;
   }
   let mut by_addr = HashMap::with_capacity(insns.len());
   for (i, insn) in insns.iter().enumerate() {
      let Ok(addr) = usize::try_from(insn.ip()) else {
         return false;
      };
      by_addr.insert(addr, i);
   }

   let mut states: Vec<Option<(isize, bool)>> = vec![None; insns.len()];
   states[0] = Some((0, false));
   let mut work = vec![0usize];
   let mut factory = InstructionInfoFactory::new();
   let mut saw_gs_stack_limit = false;
   while let Some(i) = work.pop() {
      let Some((delta, r11_from_gs)) = states[i] else {
         continue;
      };
      let insn = &insns[i];
      let info = factory.info(insn);
      let loads_gs_limit = insn.mnemonic() == Mnemonic::Mov
         && insn.op0_kind() == OpKind::Register
         && insn.op0_register() == Register::R11
         && insn.segment_prefix() == Register::GS
         && insn.memory_displacement64() == 0x10;
      if loads_gs_limit {
         saw_gs_stack_limit = true;
      }
      let mut next_delta = delta;
      let mut next_r11_from_gs = r11_from_gs;
      for used_reg in info.used_registers() {
         if !matches!(
            used_reg.access(),
            OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
         ) {
            continue;
         }
         let full = used_reg.register().full_register();
         if full == Register::RIP {
            continue;
         }
         if !full.is_gpr64() {
            return false;
         }
         if PRESERVED_MASK & (1 << full.number()) != 0 {
            return false;
         }
         if full == Register::R11 {
            if loads_gs_limit {
               next_r11_from_gs = true;
            } else {
               let keeps_gs = r11_from_gs
                  && match insn.mnemonic() {
                     Mnemonic::Lea => {
                        insn.memory_base() == Register::R11 && insn.memory_index() == Register::None
                     },
                     Mnemonic::Sub | Mnemonic::Add | Mnemonic::And => {
                        insn.op0_kind() == OpKind::Register
                           && insn.op0_register() == Register::R11
                           && !matches!(insn.op1_kind(), OpKind::Register | OpKind::Memory)
                     },
                     _ => false,
                  };
               next_r11_from_gs = keeps_gs;
            }
         }
         if full == Register::RSP {
            match insn.mnemonic() {
               Mnemonic::Sub
                  if insn.op0_kind() == OpKind::Register
                     && insn.op0_register() == Register::RSP
                     && matches!(
                        insn.op1_kind(),
                        OpKind::Immediate8to64 | OpKind::Immediate32to64 | OpKind::Immediate8
                     ) =>
               {
                  let Ok(imm) = isize::try_from(insn.immediate(1).cast_signed()) else {
                     return false;
                  };
                  if imm <= 0 {
                     return false;
                  }
                  let Some(updated) = delta.checked_sub(imm) else {
                     return false;
                  };
                  next_delta = updated;
               },
               Mnemonic::Add
                  if insn.op0_kind() == OpKind::Register
                     && insn.op0_register() == Register::RSP
                     && matches!(
                        insn.op1_kind(),
                        OpKind::Immediate8to64 | OpKind::Immediate32to64 | OpKind::Immediate8
                     ) =>
               {
                  let Ok(imm) = isize::try_from(insn.immediate(1).cast_signed()) else {
                     return false;
                  };
                  if imm <= 0 {
                     return false;
                  }
                  let Some(updated) = delta.checked_add(imm) else {
                     return false;
                  };
                  if updated > 0 {
                     return false;
                  }
                  next_delta = updated;
               },
               Mnemonic::Push | Mnemonic::Pop => {
                  if insn.mnemonic() == Mnemonic::Pop
                     && insn.op0_kind() == OpKind::Register
                     && insn.op0_register().full_register() == Register::RSP
                  {
                     return false;
                  }
                  let inc = insn.stack_pointer_increment() as isize;
                  let Some(updated) = delta.checked_add(inc) else {
                     return false;
                  };
                  if updated > 0 {
                     return false;
                  }
                  next_delta = updated;
               },
               Mnemonic::Ret => {},
               _ => return false,
            }
         }
      }
      for used_mem in info.used_memory() {
         if !matches!(
            used_mem.access(),
            OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
         ) {
            continue;
         }
         if used_mem.base() == Register::RSP && used_mem.index() == Register::None {
            let Ok(disp) = isize::try_from(used_mem.displacement().cast_signed()) else {
               return false;
            };
            let Ok(size) = isize::try_from(used_mem.memory_size().size()) else {
               return false;
            };
            let Some(start) = delta.checked_add(disp) else {
               return false;
            };
            let Some(end) = start.checked_add(size) else {
               return false;
            };
            if start >= 0 || end > 0 {
               return false;
            }
         } else if used_mem.base() == Register::R11
            && used_mem.index() == Register::None
            && r11_from_gs
         {
            // Probing page below TEB StackLimit loaded into `r11`.
         } else {
            return false;
         }
      }

      let mut push_edge = |next_idx: usize| -> bool {
         if let Some((prev_delta, prev_gs)) = states[next_idx] {
            if prev_delta != next_delta {
               return false;
            }
            if prev_gs && !next_r11_from_gs {
               states[next_idx] = Some((prev_delta, false));
               work.push(next_idx);
            }
            return true;
         }
         states[next_idx] = Some((next_delta, next_r11_from_gs));
         work.push(next_idx);
         true
      };
      match insn.flow_control() {
         FlowControl::Return => {
            if delta != 0 || insn.mnemonic() != Mnemonic::Ret || insn.op_count() != 0 {
               return false;
            }
         },
         FlowControl::Next => {
            if i + 1 >= insns.len() || !push_edge(i + 1) {
               return false;
            }
         },
         FlowControl::UnconditionalBranch => {
            let Ok(dest) = usize::try_from(insn.near_branch_target()) else {
               return false;
            };
            let Some(&dest_idx) = by_addr.get(&dest) else {
               return false;
            };
            if !push_edge(dest_idx) {
               return false;
            }
         },
         FlowControl::ConditionalBranch => {
            if i + 1 >= insns.len() || !push_edge(i + 1) {
               return false;
            }
            let Ok(dest) = usize::try_from(insn.near_branch_target()) else {
               return false;
            };
            let Some(&dest_idx) = by_addr.get(&dest) else {
               return false;
            };
            if !push_edge(dest_idx) {
               return false;
            }
         },
         _ => return false,
      }
   }
   saw_gs_stack_limit
}

/// Whether `word` is an `AArch64` indirect call (`blr`, `blraa`, `blrab`,
/// `blraaz`, `blrabz`).
pub(crate) const fn arm64_is_indirect_call(word: u32) -> bool {
   word & 0xFFFF_FC1F == 0xD63F_0000
      || word & 0xFFFF_F81F == 0xD63F_081F
      || word & 0xFFFF_F800 == 0xD73F_0800
}

/// Whether `word` is an `AArch64` indirect branch (`br`, `braa`, `brab`,
/// `braaz`, `brabz`).
pub(crate) const fn arm64_is_indirect_branch(word: u32) -> bool {
   word & 0xFFFF_FC1F == 0xD61F_0000
      || word & 0xFFFF_F81F == 0xD61F_081F
      || word & 0xFFFF_F800 == 0xD71F_0800
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm64ProbeReg {
   Unknown,
   /// Proven `<= entry_sp + max_off` (`max_off <= 0`).
   SpAtMost(isize),
   /// Proven `<= TEB.StackLimit + max_off` (`max_off <= 0`, where
   /// `TEB.StackLimit <= entry_sp`).
   TebAtMost(isize),
}

impl Arm64ProbeReg {
   const MIN_OFF: isize = -0x10_0000;

   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::SpAtMost(a), Self::SpAtMost(b)) => Self::SpAtMost(if a > b { a } else { b }),
         (Self::TebAtMost(a), Self::TebAtMost(b)) => Self::TebAtMost(if a > b { a } else { b }),
         _ => Self::Unknown,
      }
   }

   const fn sub_nonneg(self, dec: isize) -> Self {
      if dec < 0 {
         return Self::Unknown;
      }
      match self {
         Self::SpAtMost(m) => {
            let next = m.saturating_sub(dec);
            Self::SpAtMost(if next < Self::MIN_OFF { Self::MIN_OFF } else { next })
         },
         Self::TebAtMost(m) => {
            let next = m.saturating_sub(dec);
            Self::TebAtMost(if next < Self::MIN_OFF { Self::MIN_OFF } else { next })
         },
         Self::Unknown => Self::Unknown,
      }
   }

   const fn max_off(self) -> Option<isize> {
      match self {
         Self::SpAtMost(m) | Self::TebAtMost(m) => Some(m),
         Self::Unknown => None,
      }
   }
}

/// Whether `target` is a Windows arm64 `__chkstk` helper (short leaf routine
/// that preserves `x0..=x15`, `x18..=x29`, and `sp`, only probes memory
/// strictly below entry `sp` through `x16`/`x17`, makes no calls or external
/// jumps, and returns via `ret`).
#[expect(
   clippy::too_many_lines,
   clippy::cast_possible_wrap,
   reason = "verifies leaf control flow, preserved registers, and CFG pointer bounds for every probe store"
)]
pub(crate) fn arm64_is_chkstk(image: &Image<'_>, target: usize) -> bool {
   const MAX_INSNS: usize = 32;
   const MAX_PASSES: usize = 32;
   // Preserve `x0..=x15` and `x18..=x29`; only intra-call scratch `x16`/`x17`
   // may be modified.
   const PRESERVED_MASK: u32 = 0xFFFF | (0x3FFF << 18);
   let target = if image.format == Format::Pe {
      arm64::thunk_target(image, target).unwrap_or(target)
   } else {
      target
   };
   let Some(bytes) = image.read(target, MAX_INSNS * 4) else {
      return false;
   };
   let range = target..target + bytes.len();
   let words = bytes.as_chunks::<4>().0;
   let insns: Vec<(usize, Insn, u32)> = arm64::decode_all(bytes, target)
      .enumerate()
      .map(|(idx, (at, insn))| (at, insn, u32::from_le_bytes(words[idx])))
      .collect();
   if insns.is_empty() {
      return false;
   }
   let mut in_states: [Option<[Arm64ProbeReg; 2]>; MAX_INSNS] = [None; MAX_INSNS];
   in_states[0] = Some([Arm64ProbeReg::Unknown; 2]);
   let mut saw_ret = false;
   let mut converged = false;

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for idx in 0..insns.len() {
         let Some(regs) = in_states[idx] else {
            continue;
         };
         let (_, insn, word) = insns[idx];
         if matches!(insn, Insn::Bl { .. })
            || arm64_is_indirect_call(word)
            || arm64_is_indirect_branch(word)
            || (word & 0xFFFF_F000 == 0xD65F_0000 && word != 0xD65F_03C0)
            || ((word >> 25) & 0x7) == 0b111
            || (((word >> 25) & 0x5) == 0x4 && (word & (1 << 26)) != 0)
         {
            return false;
         }
         let writes = arm64_writes(word);
         if writes & PRESERVED_MASK != 0 || arm64_writes_sp(word) {
            return false;
         }
         let (simd_wb, simd_writes) = arm64_simd_struct_post_index(word);
         if simd_writes & PRESERVED_MASK != 0 {
            return false;
         }
         let wb = match insn {
            Insn::Writeback { rn, imm, .. } => Some((rn, imm)),
            _ => arm64_other(word).1,
         }
         .or(simd_wb);
         if let Some((rn, _)) = wb
            && (rn == 31 || PRESERVED_MASK & (1 << rn) != 0)
         {
            return false;
         }
         // Verify every memory store writes strictly below entry `sp`.
         match arm64_mem_write(word, Op::Other) {
            MemWrite::None => {},
            MemWrite::Base {
               base: base @ (16 | 17),
               offset,
               size,
            } => {
               let Some(max_off) = regs[usize::from(base - 16)].max_off() else {
                  return false;
               };
               let Some(start) = max_off.checked_add(offset) else {
                  return false;
               };
               let Some(end) = start.checked_add(isize::from(size)) else {
                  return false;
               };
               if start >= 0 || end > 0 {
                  return false;
               }
            },
            _ => return false,
         }

         let mut next = regs;
         let all_writes = writes | simd_writes;
         for (slot, entry) in next.iter_mut().enumerate() {
            if all_writes & (1 << (16 + slot)) != 0 {
               *entry = Arm64ProbeReg::Unknown;
            }
         }
         let rd = (word & 0x1F) as Reg;
         let rn = ((word >> 5) & 0x1F) as Reg;
         if matches!(rd, 16 | 17) {
            let slot = usize::from(rd - 16);
            match insn {
               // `ldr x16/x17, [x18, #0x10]` loads Windows `TEB.StackLimit`.
               Insn::Load {
                  rt,
                  rn: 18,
                  offset: 0x10,
                  size: 8,
               } if rt == rd => {
                  next[slot] = Arm64ProbeReg::TebAtMost(0);
               },
               // `mov x16/x17, sp` (`add xd, sp, #0`, 64-bit).
               Insn::AddImm {
                  rd: dst,
                  rn: 31,
                  imm: 0,
               } if dst == rd && word >> 31 == 1 => {
                  next[slot] = Arm64ProbeReg::SpAtMost(0);
               },
               // `mov x16/x17, x16/x17` (64-bit).
               Insn::MovReg {
                  rd: dst,
                  rm: src @ (16 | 17),
                  wide: true,
               } if dst == rd => {
                  next[slot] = regs[usize::from(src - 16)];
               },
               _ => {
                  if word & 0xDF80_0000 == 0xD100_0000 {
                     // 64-bit `sub`/`subs xd, xn, #imm`.
                     let imm12 = ((word >> 10) & 0xFFF) as isize;
                     let shift = ((word >> 22) & 1) * 12;
                     let dec = imm12 << shift;
                     if rn == 31 {
                        next[slot] = Arm64ProbeReg::SpAtMost(0).sub_nonneg(dec);
                     } else if matches!(rn, 16 | 17) {
                        next[slot] = regs[usize::from(rn - 16)].sub_nonneg(dec);
                     }
                  } else if word & 0xDFE0_0000 == 0xCB20_0000
                     && rn == 31
                     && ((word >> 16) & 0x1F) == 15
                     && ((word >> 13) & 7) == 3
                     && ((word >> 10) & 7) == 4
                  {
                     // `sub x16/x17, sp, x15, uxtx #4` (`<= sp`).
                     next[slot] = Arm64ProbeReg::SpAtMost(0);
                  } else if word & 0xFF80_0000 == 0x9200_0000 && matches!(rn, 16 | 17) {
                     // 64-bit `and xd, xn, #mask` only clears bits, never increasing address.
                     next[slot] = regs[usize::from(rn - 16)];
                  }
               },
            }
         }
         if let Some((wb_rn @ (16 | 17), by)) = wb {
            let slot = usize::from(wb_rn - 16);
            next[slot] = if by <= 0 {
               regs[slot].sub_nonneg(by.saturating_neg())
            } else {
               Arm64ProbeReg::Unknown
            };
         }

         let mut join_into = |dest_idx: usize| -> bool {
            if dest_idx >= insns.len() {
               return false;
            }
            if let Some(prev) = in_states[dest_idx] {
               let merged = [prev[0].meet(next[0]), prev[1].meet(next[1])];
               if merged != prev {
                  in_states[dest_idx] = Some(merged);
                  changed = true;
               }
            } else {
               in_states[dest_idx] = Some(next);
               changed = true;
            }
            true
         };

         match insn {
            Insn::Ret => saw_ret = true,
            Insn::B { target: dest } => {
               if !range.contains(&dest) || !(dest - target).is_multiple_of(4) {
                  return false;
               }
               if !join_into((dest - target) / 4) {
                  return false;
               }
            },
            Insn::BCond { target: dest, .. }
            | Insn::Cbz { target: dest, .. }
            | Insn::Tbz { target: dest, .. } => {
               if !range.contains(&dest) || !(dest - target).is_multiple_of(4) {
                  return false;
               }
               if !join_into((dest - target) / 4) || !join_into(idx + 1) {
                  return false;
               }
            },
            _ => {
               if !join_into(idx + 1) {
                  return false;
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   converged && saw_ret
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm64PageFact {
   Unset,
   Page { page: usize, min_set: usize },
   Unknown,
}

impl Arm64PageFact {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, x) | (x, Self::Unset) => x,
         (
            Self::Page {
               page: p1,
               min_set: s1,
            },
            Self::Page {
               page: p2,
               min_set: s2,
            },
         ) if p1 == p2 => {
            Self::Page {
               page:    p1,
               min_set: if s1 < s2 { s1 } else { s2 },
            }
         },
         _ => Self::Unknown,
      }
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm64HeldFact {
   Unset,
   Val(u64),
   Unknown,
}

impl Arm64HeldFact {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, x) | (x, Self::Unset) => x,
         (Self::Val(a), Self::Val(b)) if a == b => Self::Val(a),
         _ => Self::Unknown,
      }
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Arm64BlockFacts {
   reachable: bool,
   pages:     [Arm64PageFact; 32],
   held:      [Arm64HeldFact; 32],
}

impl Arm64BlockFacts {
   const UNREACHABLE: Self = Self {
      reachable: false,
      pages:     [Arm64PageFact::Unset; 32],
      held:      [Arm64HeldFact::Unset; 32],
   };

   const ENTRY: Self = Self {
      reachable: true,
      pages:     [Arm64PageFact::Unknown; 32],
      held:      [Arm64HeldFact::Unknown; 32],
   };

   fn meet_from(&mut self, other: &Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = *other;
         return true;
      }
      let mut changed = false;
      for (dst, &src) in self.pages.iter_mut().zip(&other.pages) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      for (dst, &src) in self.held.iter_mut().zip(&other.held) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      changed
   }
}

#[expect(
   clippy::too_many_lines,
   clippy::cast_possible_truncation,
   reason = "one arm per instruction form with CFG-joined ADRP/MOVK tracking across basic blocks"
)]
fn aarch64(image: &Image<'_>, code: &[u8], pc: usize, steps: &mut Vec<Step>) {
   const MAX_CFG_PASSES: usize = 32;
   let words = code.as_chunks::<4>().0;
   let n = words.len();
   if n == 0 {
      return;
   }
   let insns: Vec<(usize, Insn)> = arm64::decode_all(code, pc).take(n).collect();
   let range = pc..pc + n * 4;
   let caller_saved = Isa::Aarch64.caller_saved();

   // Collect internal basic-block leaders and detect indirect jumps (`br`/`braa`/`brab`).
   let mut leaders = Vec::new();
   leaders.push(0usize);
   let mut has_internal_branch = false;
   let mut has_indirect_branch = false;
   for (index, &(_, insn)) in insns.iter().enumerate() {
      let word = u32::from_le_bytes(words[index]);
      if arm64_is_indirect_branch(word) {
         has_indirect_branch = true;
         if index + 1 < n {
            leaders.push(index + 1);
         }
         continue;
      }
      match insn {
         Insn::B { target }
         | Insn::BCond { target, .. }
         | Insn::Cbz { target, .. }
         | Insn::Tbz { target, .. } => {
            if range.contains(&target) && (target - pc).is_multiple_of(4) {
               has_internal_branch = true;
               leaders.push((target - pc) / 4);
            }
            if index + 1 < n {
               leaders.push(index + 1);
            }
         },
         Insn::Ret if index + 1 < n => {
            leaders.push(index + 1);
         },
         _ => {},
      }
   }
   leaders.sort_unstable();
   leaders.dedup();

   let step_facts = |index: usize,
                     insn: Insn,
                     word: u32,
                     facts: &mut Arm64BlockFacts|
    -> (Op, Option<(Reg, isize)>, u32, MemWrite, bool) {
      let page = |rn: Reg, cur: &Arm64BlockFacts| -> Option<usize> {
         match cur.pages[usize::from(rn)] {
            Arm64PageFact::Page { page, min_set }
               if index >= min_set && index - min_set <= PAIR_REACH =>
            {
               Some(page)
            },
            _ => None,
         }
      };
      let held_val = |reg: Reg, cur: &Arm64BlockFacts| -> Option<u64> {
         match cur.held[usize::from(reg)] {
            Arm64HeldFact::Val(v) => Some(v),
            _ => None,
         }
      };
      let mut writeback = None;
      let op = match insn {
         Insn::Adrp { rd, page } => {
            if rd == 31 {
               Op::Other
            } else {
               Op::Addr {
                  reg:    rd,
                  target: page,
               }
            }
         },
         Insn::Adr { rd, target } => {
            if rd == 31 {
               Op::Other
            } else {
               Op::Addr { reg: rd, target }
            }
         },
         Insn::AddImm { rd, rn, imm } => {
            match page(rn, facts) {
               Some(page) if rd != 31 => {
                  let target = page.wrapping_add(imm);
                  Op::Addr {
                     reg:    rd,
                     // A 32-bit `add wd` zero-extends its result.
                     target: if word >> 31 == 0 {
                        target & 0xFFFF_FFFF
                     } else {
                        target
                     },
                  }
               },
               None if imm == 0 => Op::Move { dst: rd, src: rn },
               _ => {
                  Op::Offset {
                     reg:    rd,
                     base:   rn,
                     offset: imm.cast_signed(),
                  }
               },
            }
         },
         // `ldr xzr, [sp]`, a stack probe after macOS's outlined `sub sp, sp,
         // #0x1000`, loads into the zero register and leaves `sp` alone.
         Insn::Load { rt: 31, .. } => Op::Other,
         Insn::Load {
            rt,
            rn,
            offset,
            size,
         } => {
            page(rn, facts).map_or_else(
               || {
                  if rt == 31 {
                     // A load into `xzr` discards its result and must not write index 31 (`sp`).
                     Op::Other
                  } else {
                     Op::Load {
                        reg:    rt,
                        base:   rn,
                        offset: offset.cast_signed(),
                        size:   size as u8,
                     }
                  }
               },
               |page| {
                  Op::Global {
                     target: page.wrapping_add(offset),
                     store:  false,
                  }
               },
            )
         },
         Insn::Store {
            rt,
            rn,
            offset,
            size,
         } => {
            page(rn, facts).map_or_else(
               || {
                  Op::Store {
                     value:  Value::Reg(rt),
                     base:   rn,
                     offset: offset.cast_signed(),
                     size:   size as u8,
                  }
               },
               |page| {
                  Op::Global {
                     target: page.wrapping_add(offset),
                     store:  true,
                  }
               },
            )
         },
         Insn::MovZ { rd, imm, .. } if rd != 31 => {
            Op::Imm {
               reg:   rd,
               value: imm,
            }
         },
         Insn::MovK {
            rd,
            imm,
            shift,
            wide,
         } if rd != 31 => {
            held_val(rd, facts).map_or(Op::Other, |value| {
               let combined = value & !(0xFFFF << shift) | u64::from(imm) << shift;
               Op::Imm {
                  reg:   rd,
                  value: if wide {
                     combined
                  } else {
                     combined & 0xFFFF_FFFF
                  },
               }
            })
         },
         Insn::MovN { rd, imm, wide } if rd != 31 => {
            Op::Imm {
               reg:   rd,
               value: if wide { !imm } else { u64::from(!(imm as u32)) },
            }
         },
         Insn::MovReg { rd, rm: 31, .. } if rd != 31 => {
            Op::Imm {
               reg:   rd,
               value: 0,
            }
         },
         Insn::MovReg { rd, rm, .. } if rd != 31 => Op::Move { dst: rd, src: rm },
         Insn::CmpImm { rn, imm, .. } => {
            Op::Cmp {
               reg:   rn,
               value: imm as u64,
            }
         },
         // The value compared with, as wide as the register.
         Insn::CmnImm { rn, imm, wide } => {
            Op::Cmp {
               reg:   rn,
               value: if wide {
                  (imm as u64).wrapping_neg()
               } else {
                  u64::from((imm as u32).wrapping_neg())
               },
            }
         },
         Insn::Bl { target } => Op::Call(target),
         Insn::B { target } => Op::Jump(target),
         Insn::BCond { target, .. } | Insn::Cbz { target, .. } | Insn::Tbz { target, .. } => {
            Op::Branch(target)
         },
         Insn::Ret => Op::Ret,
         Insn::LdAdd { rn, .. } => {
            Op::Atomic {
               base:   rn,
               offset: 0,
            }
         },
         // Load/store exclusive, CAS and the LSE read-modify-writes.
         Insn::Other(w)
            if w & 0x3F00_0000 == 0x0800_0000 || w & 0x3F20_0C00 == 0x3820_0000 =>
         {
            Op::Atomic {
               base:   ((w >> 5) & 0x1F) as Reg,
               offset: 0,
            }
         },
         // Windows' frames over a page: `mov x15, size / 16; bl __chkstk;
         // sub sp, sp, x15, uxtx #4`.
         Insn::Other(0xCB2F_73FF) if held_val(15, facts).is_some() => {
            writeback = held_val(15, facts)
               .and_then(|units| isize::try_from(units).ok())
               .and_then(|units| units.checked_mul(-16))
               .map(|by| (31, by));
            Op::Other
         },
         Insn::Writeback { rn, imm, .. } => {
            let (op, moved) = arm64_other(word);
            writeback = moved.or(Some((rn, imm)));
            op
         },
         Insn::Other(w) => {
            let (op, moved) = arm64_other(w);
            writeback = moved;
            op
         },
         Insn::LoadReg { .. } => arm64_other(word).0,
         _ => Op::Other,
      };
      let mut writes = arm64_writes(word);
      if writeback.is_none() {
         let (simd_wb, simd_writes) = arm64_simd_struct_post_index(word);
         writeback = simd_wb;
         writes |= simd_writes;
      }
      if writeback.is_none_or(|(reg, _)| reg != 31) && arm64_writes_sp(word) {
         writes |= 1 << 31;
      }
      let mem_write = arm64_mem_write(word, op);
      let narrow = match op {
         Op::Offset { .. } | Op::Move { .. } => word >> 31 == 0,
         _ => false,
      };
      let is_call = matches!(op, Op::Call(_)) || arm64_is_indirect_call(word);
      let preserves_probe = held_val(15, facts).is_some()
         && matches!(op, Op::Call(target) if arm64_is_chkstk(image, target))
         && words.get(index + 1).copied().map(u32::from_le_bytes) == Some(0xCB2F_73FF);
      let clear_mask = writes | if is_call { caller_saved } else { 0 };
      for reg in 0..32usize {
         if clear_mask & (1 << reg) != 0 || writeback.is_some_and(|(wb, _)| usize::from(wb) == reg)
         {
            if !(preserves_probe && reg == 15) {
               facts.held[reg] = Arm64HeldFact::Unknown;
            }
            facts.pages[reg] = Arm64PageFact::Unknown;
         }
      }
      if let Insn::Adrp { rd, page } = insn
         && rd != 31
      {
         facts.pages[usize::from(rd)] = Arm64PageFact::Page {
            page,
            min_set: index,
         };
      }
      if let Op::Imm { reg, value } = op
         && let Some(slot) = facts.held.get_mut(usize::from(reg))
      {
         *slot = Arm64HeldFact::Val(value);
      }
      (op, writeback, writes, mem_write, narrow)
   };

   steps.reserve(n);
   if !has_internal_branch || has_indirect_branch {
      // Straight-line fast path, or conservative reset at leaders when an
      // indirect jump (`br`) could target any block.
      let mut cur = Arm64BlockFacts::ENTRY;
      for (index, &(at, insn)) in insns.iter().enumerate() {
         if has_indirect_branch && leaders.binary_search(&index).is_ok() {
            cur = Arm64BlockFacts::ENTRY;
         }
         let word = u32::from_le_bytes(words[index]);
         let (op, writeback, writes, mem_write, narrow) = step_facts(index, insn, word, &mut cur);
         if matches!(op, Op::Jump(_) | Op::Ret) || arm64_is_indirect_branch(word) {
            cur = Arm64BlockFacts::ENTRY;
         }
         steps.push(Step {
            at,
            len: 4,
            op,
            writeback,
            writes,
            mem_write,
            narrow,
            native: Native::Arm64(insn),
         });
      }
      return;
   }

   // CFG MUST-dataflow over basic blocks so ADRP/MOVK facts that agree across
   // all incoming edges survive branch joins, while conflicting or overwritten
   // paths drop to `Unknown`.
   let block_count = leaders.len();
   let mut block_in = vec![Arm64BlockFacts::UNREACHABLE; block_count];
   block_in[0] = Arm64BlockFacts::ENTRY;

   let run_cfg = |block_in: &mut [Arm64BlockFacts]| -> bool {
      for _ in 0..MAX_CFG_PASSES {
         let mut changed = false;
         for b in 0..block_count {
            if !block_in[b].reachable {
               continue;
            }
            let start = leaders[b];
            let end = leaders.get(b + 1).copied().unwrap_or(n);
            let mut cur = block_in[b];
            for index in start..end {
               let (_, insn) = insns[index];
               let word = u32::from_le_bytes(words[index]);
               let (op, ..) = step_facts(index, insn, word, &mut cur);
               if index + 1 == end {
                  match op {
                     Op::Ret => {},
                     Op::Jump(target) => {
                        if range.contains(&target)
                           && (target - pc).is_multiple_of(4)
                           && let Ok(tb) = leaders.binary_search(&((target - pc) / 4))
                        {
                           changed |= block_in[tb].meet_from(&cur);
                        }
                     },
                     Op::Branch(target) => {
                        if b + 1 < block_count {
                           changed |= block_in[b + 1].meet_from(&cur);
                        }
                        if range.contains(&target)
                           && (target - pc).is_multiple_of(4)
                           && let Ok(tb) = leaders.binary_search(&((target - pc) / 4))
                        {
                           changed |= block_in[tb].meet_from(&cur);
                        }
                     },
                     _ => {
                        if b + 1 < block_count {
                           changed |= block_in[b + 1].meet_from(&cur);
                        }
                     },
                  }
               }
            }
         }
         if !changed {
            return true;
         }
      }
      false
   };

   let mut converged = run_cfg(&mut block_in);
   // Seed any unreachable blocks (e.g. cold blocks) conservatively with ENTRY
   // so their intra-block ADRP pairs still decode and merge safely.
   while converged {
      let Some(unreached) = block_in.iter().position(|b| !b.reachable) else {
         break;
      };
      block_in[unreached] = Arm64BlockFacts::ENTRY;
      converged = run_cfg(&mut block_in);
   }
   if !converged {
      block_in.fill(Arm64BlockFacts::ENTRY);
   }

   for b in 0..block_count {
      let start = leaders[b];
      let end = leaders.get(b + 1).copied().unwrap_or(n);
      let mut cur = block_in[b];
      for index in start..end {
         let (at, insn) = insns[index];
         let word = u32::from_le_bytes(words[index]);
         let (op, writeback, writes, mem_write, narrow) = step_facts(index, insn, word, &mut cur);
         steps.push(Step {
            at,
            len: 4,
            op,
            writeback,
            writes,
            mem_write,
            narrow,
            native: Native::Arm64(insn),
         });
      }
   }
}

/// The general-purpose registers an arm64 instruction writes, `x31` aside
/// since it is `sp` or the zero register. Loads into SIMD registers and FP
/// data processing write none, conversions to an integer register aside.
const fn arm64_writes(word: u32) -> u32 {
   const fn bit(reg: u32) -> u32 {
      if reg == 31 { 0 } else { 1 << reg }
   }
   let rd = bit(word & 0x1F);
   let rt2 = bit((word >> 10) & 0x1F);
   let rs = bit((word >> 16) & 0x1F);
   let load = word & 0x40_0000 != 0;
   match (word >> 25) & 0xF {
      // Data processing, immediate and register.
      0b1000 | 0b1001 | 0b0101 | 0b1101 => rd,
      // `mrs`, and `bl`/`blr`/`blraa`/`blrab`'s link register.
      0b1010 | 0b1011 => {
         if word & 0xFFF0_0000 == 0xD530_0000 {
            rd
         } else if word & 0xFC00_0000 == 0x9400_0000 || arm64_is_indirect_call(word) {
            bit(30)
         } else {
            0
         }
      },
      // Loads and stores, the vector ones writing no general register.
      class if class & 0b0101 == 0b0100 => {
         if word & 0x0400_0000 != 0 {
            0
         } else if word & 0x3B00_0000 == 0x1800_0000 {
            if word >> 30 == 3 { 0 } else { rd }
         } else if word & 0x3A00_0000 == 0x2800_0000 {
            if load { rd | rt2 } else { 0 }
         } else if word & 0x3F00_0000 == 0x0800_0000 {
            // Exclusives and compare-and-swaps write their status or old value.
            if word & 0xBFA0_0000 == 0x0820_0000 {
               // `casp` writes the compare/result pair `(Rs, Rs + 1)`.
               let rs_num = (word >> 16) & 0x1F;
               bit(rs_num) | bit((rs_num + 1) & 0x1F)
            } else if word & 0x3FA0_0000 == 0x08A0_0000 {
               // Single-register `cas` writes only `Rs`.
               rs
            } else {
               rd | rs | if load { rt2 } else { 0 }
            }
         } else if word & 0xC0_0000 == 0 && word & 0x20_0C00 != 0x20_0000 {
            0
         } else {
            rd
         }
      },
      // Conversions from a floating-point register to an integer one.
      _ if word & 0x5F20_FC00 == 0x1E20_0000 && matches!((word >> 16) & 7, 0 | 1 | 4 | 5 | 6) => rd,
      // Advanced SIMD vector-element-to-GPR moves (`smov`, `umov`).
      _ if word & 0xBFE0_EC00 == 0x0E00_2C00 => rd,
      // Fixed-point floating-point-to-integer conversions (`fcvtzs`, `fcvtzu`).
      _ if word & 0x7F3E_0000 == 0x1E18_0000 => rd,
      _ => 0,
   }
}

/// Whether an arm64 instruction writes `sp` as its destination (`Rd == 31` in
/// an instruction class where register 31 encodes `sp` rather than `xzr`).
const fn arm64_writes_sp(word: u32) -> bool {
   if word & 0x1F != 31 {
      return false;
   }
   word & 0x3F80_0000 == 0x1100_0000
      || word & 0x3FE0_0000 == 0x0B20_0000
      || (word & 0x1F80_0000 == 0x1200_0000 && (word >> 29) & 3 != 3)
}

/// Base-register update for post-indexed ARM64 SIMD structure loads/stores
/// (`ld1`..`ld4`, `st1`..`st4`, `ld1r`..`ld4r`), returning `(writeback, writes)`
/// where immediate post-index sets `writeback` and register post-index sets
/// `1 << rn` in `writes`.
#[expect(
   clippy::cast_possible_wrap,
   reason = "masked register numbers and bounded SIMD transfer sizes (1..=64 bytes) fit Reg/isize"
)]
const fn arm64_simd_struct_post_index(word: u32) -> (Option<(Reg, isize)>, u32) {
   let rn = ((word >> 5) & 0x1F) as Reg;
   let rm = ((word >> 16) & 0x1F) as Reg;
   // Advanced SIMD load/store multiple structures (post-indexed).
   if word & 0xBFA0_0000 == 0x0C80_0000 {
      if rm != 31 {
         return (None, 1 << rn);
      }
      let q = (word >> 30) & 1;
      let regs: isize = match (word >> 12) & 0xF {
         0 | 2 => 4,
         4 | 6 => 3,
         7 => 1,
         8 | 10 => 2,
         _ => return (None, 1 << rn),
      };
      return (Some((rn, regs * if q != 0 { 16 } else { 8 })), 0);
   }
   // Advanced SIMD load/store single structure (post-indexed).
   if word & 0xBF80_0000 == 0x0D80_0000 {
      if rm != 31 {
         return (None, 1 << rn);
      }
      let r = (word >> 21) & 1;
      let opcode = (word >> 13) & 7;
      let size = (word >> 10) & 3;
      let load = (word >> 22) & 1;
      let count = ((((opcode & 1) << 1) | r) + 1) as isize;
      let elem: isize = match opcode >> 1 {
         0 => 1,
         1 => 2,
         2 => if size & 1 == 0 { 4 } else { 8 },
         3 if load != 0 => 1 << size,
         _ => return (None, 1 << rn),
      };
      return (Some((rn, count * elem)), 0);
   }
   (None, 0)
}

/// Typed memory write effect of an arm64 instruction for spill/alias tracking.
#[expect(
   clippy::cast_possible_wrap,
   clippy::too_many_lines,
   reason = "each field is masked to its encoded width before the cast across AArch64 load/store forms"
)]
fn arm64_mem_write(word: u32, op: Op) -> MemWrite {
   if ((word >> 25) & 0b0101) != 0b0100 {
      return MemWrite::None;
   }
   let rn = ((word >> 5) & 0x1F) as Reg;
   let signed =
      |value: u32, bits: u32| ((value << (32 - bits)).cast_signed() >> (32 - bits)) as isize;
   // Load/store register pair (`ldp`/`stp`/`ldnp`/`stnp`), integer or SIMD.
   if word & 0x3A00_0000 == 0x2800_0000 {
      if word & (1 << 22) != 0 {
         return MemWrite::None;
      }
      let simd = word & (1 << 26) != 0;
      let opc = word >> 30;
      let mode = (word >> 23) & 3;
      let elem_size = if simd {
         (opc <= 2).then(|| 4u8 << opc)
      } else if opc == 0 {
         Some(4)
      } else if opc == 2 {
         Some(8)
      } else {
         None
      };
      let Some(elem_size) = elem_size else {
         return MemWrite::Unknown;
      };
      let imm = signed((word >> 15) & 0x7F, 7) * isize::from(elem_size);
      let offset = if mode == 1 { 0 } else { imm };
      return MemWrite::Base {
         base: rn,
         offset,
         size: elem_size * 2,
      };
   }
   // Load/store register (unsigned immediate offset), integer or SIMD.
   if word & 0x3B00_0000 == 0x3900_0000 {
      let simd = word & (1 << 26) != 0;
      let scale = word >> 30;
      let opc = (word >> 22) & 3;
      let is_store = opc == 0 || (simd && scale == 0 && opc == 2);
      if !is_store || matches!(op, Op::Global { store: true, .. }) {
         return MemWrite::None;
      }
      let size = if simd && scale == 0 && opc == 2 { 16 } else { 1u8 << scale };
      let offset = (((word >> 10) & 0xFFF) as isize) * isize::from(size);
      return MemWrite::Base {
         base: rn,
         offset,
         size,
      };
   }
   // Load/store register (unscaled / pre- / post-index / unprivileged), integer or SIMD.
   if word & 0x3B20_0000 == 0x3800_0000 {
      let simd = word & (1 << 26) != 0;
      let scale = word >> 30;
      let opc = (word >> 22) & 3;
      let is_store = opc == 0 || (simd && scale == 0 && opc == 2);
      if !is_store {
         return MemWrite::None;
      }
      let size = if simd && scale == 0 && opc == 2 { 16 } else { 1u8 << scale };
      let imm = signed((word >> 12) & 0x1FF, 9);
      let mode = (word >> 10) & 3;
      let offset = if mode == 1 { 0 } else { imm };
      return MemWrite::Base {
         base: rn,
         offset,
         size,
      };
   }
   // Load/store register (register offset), integer or SIMD.
   if word & 0x3B20_0C00 == 0x3820_0800 {
      let simd = word & (1 << 26) != 0;
      let scale = word >> 30;
      let opc = (word >> 22) & 3;
      let is_store = opc == 0 || (simd && scale == 0 && opc == 2);
      return if is_store { MemWrite::Unknown } else { MemWrite::None };
   }
   // LSE atomic memory operations (`ldadd`, `swp`, `ldclr`, `ldeor`, `ldset`).
   if word & 0x3F20_8C00 == 0x3820_0000 {
      return MemWrite::Base {
         base:   rn,
         offset: 0,
         size:   1u8 << (word >> 30),
      };
   }
   // Load/store exclusive, ordered, and CAS/CASP.
   if word & 0x3F00_0000 == 0x0800_0000 {
      let pure_load =
         (word & 0x00E0_0000 == 0x0040_0000) || (word & 0x80E0_0000 == 0x8060_0000);
      if pure_load {
         return MemWrite::None;
      }
      let is_pair = word & 0x00A0_0000 == 0x0020_0000;
      let size = if is_pair {
         if (word >> 30) & 1 == 1 { 16 } else { 8 }
      } else {
         1u8 << (word >> 30)
      };
      return MemWrite::Base {
         base: rn,
         offset: 0,
         size,
      };
   }
   // Load register (PC-relative literal) and `ldapr`.
   if word & 0x3B00_0000 == 0x1800_0000 || word & 0x3FFF_FC00 == 0x38BF_C000 {
      return MemWrite::None;
   }
   // Advanced SIMD load/store structures (`ld1`..`ld4` vs `st1`..`st4`).
   if word & 0xBF00_0000 == 0x0C00_0000 {
      return if word & (1 << 22) != 0 {
         MemWrite::None
      } else {
         MemWrite::Unknown
      };
   }
   MemWrite::Unknown
}

/// The forms [`arm64::decode`] leaves as [`Insn::Other`] that track stack and
/// field values: general register pairs, unscaled and indexed single loads and
/// stores, register-offset loads, and `sub` of an immediate. Each comes with
/// the base register an indexed form moves.
#[allow(
   clippy::cast_possible_truncation,
   clippy::cast_possible_wrap,
   reason = "each field is masked to its encoded width before the cast"
)]
fn arm64_other(word: u32) -> (Op, Option<(Reg, isize)>) {
   let rt = (word & 0x1F) as Reg;
   let rn = ((word >> 5) & 0x1F) as Reg;
   let signed =
      |value: u32, bits: u32| ((value << (32 - bits)).cast_signed() >> (32 - bits)) as isize;
   // `ldp`/`stp`/`ldpsw`: opc 101 V mode L imm7 Rt2 Rn Rt, mode 1 post, 2
   // offset, 3 pre. SIMD pairs only matter for moving `sp`.
   let (mode, opc, load) = ((word >> 23) & 7, word >> 30, word & (1 << 22) != 0);
   if word & 0x3E00_0000 == 0x2C00_0000 && matches!(mode, 1 | 3) {
      let imm = signed((word >> 15) & 0x7F, 7) * (4 << opc);
      return (Op::Other, Some((rn, imm)));
   }
   if word & 0x3E00_0000 == 0x2800_0000
      && matches!(mode, 1..=3)
      && (opc == 0 || opc == 2 || (opc == 1 && load))
   {
      let size: u8 = if opc == 2 { 8 } else { 4 };
      let imm = signed((word >> 15) & 0x7F, 7) * isize::from(size);
      let regs = [rt, ((word >> 10) & 0x1F) as Reg];
      let offset = if mode == 1 { 0 } else { imm };
      let op = if load {
         Op::LoadPair {
            regs,
            base: rn,
            offset,
            size,
         }
      } else {
         Op::StorePair {
            values: regs,
            base: rn,
            offset,
            size,
         }
      };
      return (op, (mode != 2).then_some((rn, imm)));
   }
   // `ldur`/`stur` and the indexed `ldr`/`str`: size 111 0 00 opc 0 imm9 mode
   // Rn Rt, mode 0 unscaled, 1 post, 3 pre.
   let (mode, opc, scale) = ((word >> 10) & 3, (word >> 22) & 3, word >> 30);
   let prefetch = (scale == 3 && opc >= 2) || (scale == 2 && opc == 3);
   if word & 0x3F20_0000 == 0x3C00_0000 && matches!(mode, 1 | 3) {
      return (Op::Other, Some((rn, signed((word >> 12) & 0x1FF, 9))));
   }
   if word & 0x3F20_0000 == 0x3800_0000 && mode != 2 && !prefetch {
      let size = 1u8 << scale;
      let imm = signed((word >> 12) & 0x1FF, 9);
      let offset = if mode == 1 { 0 } else { imm };
      let op = if opc == 0 {
         Op::Store {
            value: Value::Reg(rt),
            base: rn,
            offset,
            size,
         }
      } else if rt == 31 {
         Op::Other
      } else {
         Op::Load {
            reg: rt,
            base: rn,
            offset,
            size,
         }
      };
      return (op, (mode != 0).then_some((rn, imm)));
   }
   // `ldr rt, [rn, rm{, extend {#amount}}]`: size 111 0 00 opc 1 Rm option S
   // 10 Rn Rt, S scaling the index by the access size.
   if word & 0x3F20_0C00 == 0x3820_0800 && opc != 0 && !prefetch {
      let size = 1u8 << scale;
      let op = if rt == 31 {
         Op::Other
      } else {
         Op::LoadIndexed {
            reg: rt,
            base: rn,
            index: ((word >> 16) & 0x1F) as Reg,
            scale: if word & 0x1000 != 0 { size } else { 1 },
            offset: 0,
            size,
         }
      };
      return (op, None);
   }
   // `sub rd, rn, #imm{, lsl #12}`.
   if word & 0x7F80_0000 == 0x5100_0000 {
      let imm = (((word >> 10) & 0xFFF) as isize) << if word & (1 << 22) != 0 { 12 } else { 0 };
      return (
         Op::Offset {
            reg:    rt,
            base:   rn,
            offset: -imm,
         },
         None,
      );
   }
   (Op::Other, None)
}

/// How far after an `adrp` its `add` or `ldr` is looked for, as in
/// [`arm64::code_refs`].
pub const PAIR_REACH: usize = 12;
