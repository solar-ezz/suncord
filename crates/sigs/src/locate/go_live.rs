//! Where Windows Phoenix fixes a Go Live share's profile, preset record, capture cadence and
//! capture rate, and the video codecs a voice connection offers to encode.
//!
//! Each target is found from a log string it or its caller prints, then checked by the
//! instructions that make it what it is. Every offset is decoded from the instruction that
//! reads or writes it, so a new build yields the same roles or a miss.

use std::collections::{
   BTreeSet,
   HashMap,
};

use iced_x86::{
   Decoder,
   DecoderOptions,
   Instruction,
   InstructionInfoFactory,
   Mnemonic,
   OpAccess,
   OpKind,
   Register,
};

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
      Value,
      flow::{
         self,
         Val,
      },
      op,
   },
};

/// Printed by the function that plans a capture and applies the sender profile.
const SENDER_CALLER: &[u8] = b"capture overrides applied live";
/// Printed by the Go Live settings functions that build the preset record.
const QUALITY_CALLERS: [&[u8]; 2] =
   [b"Go Live capture settings not applied", b"go live: no preset picked"];
/// Printed by the two capture thread functions that compute the cadence.
const CADENCE_CALLERS: [&[u8]; 2] = [b"RsScreenCapture", b"capture thread exited"];
const DISPLAY_START: &[u8] = b"Graphics capture (display) start failed";
const WINDOW_START: &[u8] = b"Graphics capture (window) start failed";
/// Printed by the voice connection when the server picks a codec it may not encode.
const CODECS_CALLER: &[u8] = b"the server picked a codec the A/V overrides deny";
/// Rust's `String` is 24 bytes, its text pointer and length 8 bytes apart.
const STRING_BYTES: usize = 24;

/// The preset record `{kind, width, height, fps, min, initial, max}`.
const RECORD_BYTES: usize = 28;
/// Phoenix's capture cadence `{resize, width, height, fps}`.
const CADENCE_BYTES: usize = 16;
/// The preset table's top rate, which the cadence also clamps to.
pub const PRESET_MAX_FPS: u64 = 60;

/// `apply(engine, profile, seconds, nanos)`, which copies the screenshare profile into the
/// engine and runs its bitrate budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Sender {
   pub apply:   usize,
   /// Engine byte the budget reads first and compares to 1 (screenshare).
   pub kind:    usize,
   /// Where the engine keeps its copy of the profile.
   pub profile: usize,
}

/// `build(out, height, fps) -> out`, the preset record builder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Quality {
   pub build:  usize,
   /// Byte offsets of `width`, `height` and `fps` in the record.
   pub width:  usize,
   pub height: usize,
   pub fps:    usize,
}

/// `cadence(out, request, width, height) -> out`, which clamps the capture rate to the preset
/// table's top rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cadence {
   pub func:        usize,
   /// Byte offset of the request's `max_fps` (`f64`).
   pub request_fps: usize,
   /// Byte offset of `fps` in the result.
   pub fps:         usize,
}

/// A capturer's `start(out, capturer, arg)` and `set_frame_rate(capturer, fps)` methods and the
/// session record they share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Capture {
   pub start:          usize,
   pub set_frame_rate: usize,
   /// Capturer offset of the current session record.
   pub session:        usize,
   /// Session offset of the tag byte, 2 when there is no session.
   pub session_tag:    usize,
   /// Session offset of the `GraphicsCaptureSession` interface pointer.
   pub session_com:    usize,
   /// Phoenix's own interval numerator, `ticks / fps`.
   pub interval_ticks: u32,
}

/// `build(out, connection) -> out`, which builds the codec list a voice connection advertises
/// with Phoenix's A/V overrides applied, and the layout of that list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Codecs {
   pub build:    usize,
   /// Byte offsets of the built list's element pointer, length and capacity.
   pub list_ptr: usize,
   pub list_len: usize,
   pub list_cap: usize,
   /// Size of one codec entry.
   pub stride:   usize,
   /// Entry offsets of the codec name's and media kind's text pointers (each length follows
   /// 8 bytes later).
   pub name:     usize,
   pub kind:     usize,
   /// Entry offset of the `encode` flag the overrides clear for a denied codec.
   pub encode:   usize,
}

/// The hooks take Win64 arguments and drive Windows Graphics Capture, so other builds, which
/// share the strings, never match.
#[must_use]
pub fn windows(ix: &Index<'_>) -> bool {
   ix.isa == (Isa::X86_64 { win64: true })
}

fn only_windows(ix: &Index<'_>) -> Found<()> {
   if windows(ix) { Ok(()) } else { Err("Go Live hooks are Windows only".into()) }
}

fn arg(ix: &Index<'_>, index: usize) -> Found<Reg> {
   ix.isa
      .arg(index)
      .ok_or_else(|| format!("no register for argument {index}"))
}

const fn has(mask: u32, reg: Reg) -> bool {
   mask & 1 << reg != 0
}

/// Before each step, the registers holding what `entry` held on entry, a bit per [`Reg`] like
/// [`Step::writes`].
fn copies(isa: Isa, steps: &[Step], entry: Reg) -> Vec<u32> {
   let mut held = Vec::with_capacity(steps.len());
   flow::follow(isa, steps, entry, |_, holds| {
      held.push((0..32).filter(|&reg| holds(reg)).fold(0, |mask, reg| mask | 1 << reg));
   });
   held
}

/// A field offset, which is never negative.
fn field(offset: isize) -> Option<usize> {
   usize::try_from(offset).ok()
}

/// The one distinct value `found` yields, so a locator never settles for the first of several.
fn only<T: Ord>(found: impl IntoIterator<Item = T>) -> Option<T> {
   let mut distinct = found.into_iter().collect::<BTreeSet<_>>().into_iter();
   match (distinct.next(), distinct.next()) {
      (Some(one), None) => Some(one),
      _ => None,
   }
}

/// Whether `steps` leave `xmm` alone: no call, and no instruction writing it, named or not
/// (`vzeroall` writes every vector register without naming one).
fn keeps(ix: &Index<'_>, steps: &[Step], xmm: Register) -> bool {
   let mut info = InstructionInfoFactory::new();
   steps.iter().all(|step| {
      !flow::calls(step)
         && x86(ix, step).is_some_and(|insn| {
            info.info(&insn).used_registers().iter().all(|used| {
               used.register().full_register() != xmm.full_register() || !writes(used.access())
            })
         })
   })
}

const fn writes(access: OpAccess) -> bool {
   matches!(
      access,
      OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
   )
}

const fn reads(access: OpAccess) -> bool {
   matches!(
      access,
      OpAccess::Read | OpAccess::CondRead | OpAccess::ReadWrite | OpAccess::ReadCondWrite
   )
}

/// `step` decoded again, for the operands an [`Op`] leaves out.
fn x86(ix: &Index<'_>, step: &Step) -> Option<Instruction> {
   let code = ix.image.read(step.at, usize::from(step.len))?;
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   (!insn.is_invalid()).then_some(insn)
}

fn gpr(register: Register) -> Option<Reg> {
   let full = register.full_register();
   full.is_gpr64().then(|| Reg::try_from(full.number()).ok()).flatten()
}

/// Operand `op` as `[base + index + disp]`.
struct Mem {
   base:    Reg,
   disp:    isize,
   indexed: bool,
}

fn mem(insn: &Instruction, op: u32) -> Option<Mem> {
   if insn.op_kind(op) != OpKind::Memory {
      return None;
   }
   Some(Mem {
      base:    gpr(insn.memory_base())?,
      disp:    isize::try_from(insn.memory_displacement64().cast_signed()).ok()?,
      indexed: insn.memory_index() != Register::None,
   })
}

fn func_within<'ix>(ix: &'ix Index<'ix>, at: usize, most: usize) -> Option<Func<'ix>> {
   ix.func(at).ok().filter(|func| func.size() <= most)
}

/// Functions every string's users call.
fn shared_callees(ix: &Index<'_>, texts: &[&[u8]]) -> Found<BTreeSet<usize>> {
   let mut shared = None::<BTreeSet<usize>>;
   for text in texts {
      let users = ix.literal(text);
      if users.is_empty() {
         return Err(format!("no function prints {:?}", String::from_utf8_lossy(text)));
      }
      let called = users.iter().flat_map(Func::calls).collect::<BTreeSet<_>>();
      shared = Some(match shared {
         Some(prev) => prev.intersection(&called).copied().collect(),
         None => called,
      });
   }
   Ok(shared.unwrap_or_default())
}

/// Every call site of `target` passes its first argument as an address in the caller's frame,
/// the out parameter the detour writes, so `target` is no helper shared with other uses.
fn called_with_out(ix: &Index<'_>, target: usize, what: &str) -> Found<()> {
   let out = usize::from(arg(ix, 0)?);
   let sites = ix.call_sites(target).len();
   let mut passing = 0;
   for caller in ix.func(target)?.callers() {
      flow::walk(ix.isa, &caller.steps(), |_, step, regs| {
         if step.op == Op::Call(target) && matches!(regs[out], Val::Stack(_)) {
            passing += 1;
         }
      });
   }
   if sites == 0 || passing != sites {
      return Err(format!("{passing} of {what}'s {sites} calls pass an out parameter"));
   }
   Ok(())
}

pub fn sender(ix: &Index<'_>) -> Found<Sender> {
   only_windows(ix)?;
   let caller = ix.literal(SENDER_CALLER).one("sender profile caller")?;
   let found = caller
      .calls()
      .into_iter()
      .collect::<BTreeSet<_>>()
      .into_iter()
      .filter_map(|at| func_within(ix, at, 0x400))
      .filter_map(|func| apply_shape(ix, func))
      .collect::<Vec<_>>();
   let &[Apply {
      func: apply,
      profile,
      budget,
   }] = found.as_slice()
   else {
      return Err(format!("sender profile copy matched {} callees", found.len()));
   };
   // The detour assumes this caller's arguments.
   let sites = ix.call_sites(apply);
   if sites.len() != 1 || ix.function(sites[0]).map(|func| func.start) != Some(caller.start) {
      return Err(format!("sender {apply:#x} has {} call sites", sites.len()));
   }
   Ok(Sender {
      apply,
      kind: budget_kind(ix, budget, profile)?,
      profile,
   })
}

/// A sender candidate: its entry, where it copies the profile into the engine, and the budget.
struct Apply {
   func:    usize,
   profile: usize,
   budget:  usize,
}

/// `mov r, [profile+16]; mov [engine+X+16], r` copying the 8-byte tail (another sender copies a
/// 20-byte profile), the 16-byte head moved to `[engine+X]` through one `xmm` register, and the
/// budget as the last call.
fn apply_shape(ix: &Index<'_>, func: Func<'_>) -> Option<Apply> {
   let steps = func.steps();
   let head = &steps[..steps.len().min(16)];
   let by_engine = copies(ix.isa, head, arg(ix, 0).ok()?);
   let by_profile = copies(ix.isa, head, arg(ix, 1).ok()?);
   let moves = head
      .iter()
      .enumerate()
      .filter(|(_, step)| matches!(step.native, Native::X86(Mnemonic::Movups)))
      .filter_map(|(index, step)| Some((index, x86(ix, step)?)))
      .collect::<Vec<_>>();
   let copied = |at: usize| {
      moves.windows(2).any(|pair| {
         let ((from, read), (to, write)) = (&pair[0], &pair[1]);
         let read_head = mem(read, 1).is_some_and(|src| {
            has(by_profile[*from], src.base) && src.disp == 0 && !src.indexed
         });
         let write_head = mem(write, 0).is_some_and(|dst| {
            has(by_engine[*to], dst.base) && field(dst.disp) == Some(at) && !dst.indexed
         });
         // The load's destination register reaches the store's source unchanged.
         let xmm = read.op0_register();
         let kept = write.op1_register() == xmm && keeps(ix, &head[from + 1..*to], xmm);
         read_head && write_head && kept
      })
   };
   // The sender also copies the profile into its own frame, so only the copy into the engine
   // counts, and there must be one.
   let profiles = head.iter().enumerate().filter_map(|(load, step)| {
      let Op::Load {
         reg: word,
         base,
         offset: 16,
         size: 8,
      } = step.op
      else {
         return None;
      };
      if !has(by_profile[load], base) {
         return None;
      }
      // The first step that overwrites the word (a call clobbering it too) or stores it.
      let clobbers = |step: &Step| flow::calls(step) && has(ix.isa.caller_saved(), word);
      let store = load
         + 1
         + head[load + 1..].iter().position(|step| {
            has(step.writes, word)
               || clobbers(step)
               || matches!(step.op, Op::Store { value: Value::Reg(reg), .. } if reg == word)
         })?;
      let Op::Store {
         base,
         offset: tail,
         size: 8,
         ..
      } = head[store].op
      else {
         return None;
      };
      let at = field(tail)?.checked_sub(16)?;
      (has(by_engine[store], base) && copied(at)).then_some(at)
   });
   let profile = only(profiles)?;
   let budget = steps.iter().rev().find_map(|step| match step.op {
      Op::Call(target) => Some(target),
      _ => None,
   })?;
   Some(Apply {
      func: func.start,
      profile,
      budget,
   })
}

/// The one engine byte the budget compares to 1, once the budget is seen reading the profile's
/// height and fps where the sender copied it.
fn budget_kind(ix: &Index<'_>, budget: usize, profile: usize) -> Found<usize> {
   let steps = ix.func(budget)?.head(48);
   let by_engine = copies(ix.isa, &steps, arg(ix, 0)?);
   let engine_load = |index: usize| match steps[index].op {
      Op::Load {
         reg,
         base,
         offset,
         size,
      } if has(by_engine[index], base) => Some((reg, field(offset)?, size)),
      _ => None,
   };
   let reads = |at: usize| {
      (0..steps.len())
         .any(|index| engine_load(index).is_some_and(|(_, o, size)| o == at && size == 4))
   };
   if !reads(profile + 4) || !reads(profile + 8) {
      return Err(format!("budget {budget:#x} reads no profile at +{profile:#x}"));
   }
   only((0..steps.len().saturating_sub(1)).filter_map(|index| {
      let (reg, at, size) = engine_load(index)?;
      let compared = steps[index + 1].op == Op::Cmp { reg, value: 1 };
      (size == 1 && compared).then_some(at)
   }))
   .ok_or_else(|| format!("budget {budget:#x} checks no single media kind"))
}

pub fn quality(ix: &Index<'_>) -> Found<Quality> {
   only_windows(ix)?;
   let found = shared_callees(ix, &QUALITY_CALLERS)?
      .into_iter()
      .filter_map(|at| func_within(ix, at, 0x200))
      .filter_map(|func| record_fields(ix, func))
      .collect::<Vec<_>>();
   let &[quality] = found.as_slice() else {
      return Err(format!("preset record builder matched {} callees", found.len()));
   };
   called_with_out(ix, quality.build, "preset record builder")?;
   Ok(quality)
}

/// A store into the preset record.
struct RecordStore {
   at:     usize,
   size:   usize,
   /// What the stored register holds: an argument, or neither.
   height: bool,
   fps:    bool,
   reg:    bool,
}

/// `or dword [out], -1` (no preset), `mov [out+H], height` and `mov [out+F], fps` from the
/// arguments, the computed width stored right below the height, and `out` returned with the
/// whole record stored on every path but the no-preset one.
fn record_fields(ix: &Index<'_>, func: Func<'_>) -> Option<Quality> {
   let steps = func.steps();
   let by_out = copies(ix.isa, &steps, arg(ix, 0).ok()?);
   let by_height = copies(ix.isa, &steps, arg(ix, 1).ok()?);
   let by_fps = copies(ix.isa, &steps, arg(ix, 2).ok()?);
   let invalid_at = steps
      .iter()
      .zip(&by_out)
      .enumerate()
      .filter(|(_, (step, held))| {
         matches!(step.native, Native::X86(Mnemonic::Or))
            && x86(ix, step).is_some_and(|insn| {
               mem(&insn, 0)
                  .is_some_and(|dst| has(**held, dst.base) && dst.disp == 0 && !dst.indexed)
                  && insn.immediate(1) & 0xFFFF_FFFF == 0xFFFF_FFFF
            })
      })
      .map(|(index, _)| index)
      .collect::<BTreeSet<_>>();
   let invalid = !invalid_at.is_empty();
   let mut written = HashMap::new();
   let mut stores = Vec::new();
   for (index, step) in steps.iter().enumerate() {
      let Op::Store {
         value,
         base,
         offset,
         size,
      } = step.op
      else {
         continue;
      };
      if !has(by_out[index], base) {
         continue;
      }
      let reg = match value {
         Value::Reg(reg) => Some(reg),
         Value::Imm(_) => None,
      };
      let at = field(offset)?;
      written.insert(index, bytes(at, usize::from(size))?);
      stores.push(RecordStore {
         at,
         size: usize::from(size),
         height: reg.is_some_and(|reg| has(by_height[index], reg)),
         fps:    reg.is_some_and(|reg| has(by_fps[index], reg)),
         reg:    reg.is_some(),
      });
   }
   let end = stores
      .iter()
      .map(|store| store.at.checked_add(store.size))
      .collect::<Option<Vec<_>>>()?
      .into_iter()
      .max()?;
   let covered = every_path_fills(&steps, &written, &invalid_at);
   let returns = steps.iter().zip(&by_out).any(|(step, &held)| {
      matches!(step.op, Op::Move { dst, src } if dst == ix.isa.ret() && has(held, src))
   });
   let word = |pick: fn(&RecordStore) -> bool| {
      only(stores.iter().filter(|store| pick(store) && store.size == 4).map(|store| store.at))
   };
   let height = word(|store| store.height)?;
   let fps = word(|store| store.fps)?;
   let width = height.checked_sub(4)?;
   let computed = stores.iter().any(|store| {
      store.at == width && store.size == 4 && store.reg && !store.height && !store.fps
   });
   (invalid
      && covered
      && returns
      && computed
      && width != fps
      && height != fps
      && end == RECORD_BYTES
      && [width, height, fps].iter().all(|&at| at > 0 && at % 4 == 0 && at + 4 <= RECORD_BYTES))
   .then_some(Quality {
      build: func.start,
      width,
      height,
      fps,
   })
}

/// The record bytes `at..at + size` as a mask, or `None` past the record.
fn bytes(at: usize, size: usize) -> Option<u32> {
   let end = at.checked_add(size).filter(|&end| end <= RECORD_BYTES && size > 0)?;
   Some((at..end).fold(0, |mask, byte| mask | 1 << byte))
}

/// Whether every path to a return stores the whole record, or marks it as no preset (the
/// runtime reads only `kind` then). Paths are kept apart rather than met, since the no-preset
/// path joins the others before the return; back edges are not followed.
fn every_path_fills(
   steps: &[Step],
   written: &HashMap<usize, u32>,
   invalid_at: &BTreeSet<usize>,
) -> bool {
   const ALL: u32 = (1 << RECORD_BYTES) - 1;
   // Each path's record bytes stored so far, and whether it marked the record as no preset.
   let mut paths = BTreeSet::from([(0_u32, false)]);
   let mut incoming = HashMap::<usize, BTreeSet<(u32, bool)>>::new();
   for (index, step) in steps.iter().enumerate() {
      if let Some(joined) = incoming.remove(&step.at) {
         paths.extend(joined);
      }
      let store = written.get(&index).copied().unwrap_or(0);
      let marks = invalid_at.contains(&index);
      paths = paths
         .into_iter()
         .map(|(bytes, invalid)| (bytes | store, invalid || marks))
         .collect();
      match step.op {
         Op::Branch(target) => incoming.entry(target).or_default().extend(paths.iter().copied()),
         Op::Jump(target) => {
            incoming.entry(target).or_default().extend(std::mem::take(&mut paths));
         },
         Op::Ret => {
            if paths.iter().any(|&(bytes, invalid)| bytes != ALL && !invalid) {
               return false;
            }
            paths.clear();
         },
         // An indirect jump leaves paths this check can't follow.
         Op::Other if matches!(step.native, Native::X86(Mnemonic::Jmp)) => return false,
         _ => {},
      }
   }
   true
}

pub fn cadence(ix: &Index<'_>) -> Found<Cadence> {
   only_windows(ix)?;
   let found = shared_callees(ix, &CADENCE_CALLERS)?
      .into_iter()
      .filter_map(|at| func_within(ix, at, 0x400))
      .filter_map(|func| cadence_shape(ix, func))
      .collect::<Vec<_>>();
   let &[cadence] = found.as_slice() else {
      return Err(format!("capture cadence matched {} callees", found.len()));
   };
   let threads = CADENCE_CALLERS
      .iter()
      .flat_map(|text| ix.literal(text).into_iter().map(|user| user.start))
      .collect::<BTreeSet<_>>();
   let callers = ix.func(cadence.func)?.callers();
   if callers.is_empty() || callers.iter().any(|caller| !threads.contains(&caller.start)) {
      return Err(format!(
         "capture cadence {:#x} has callers outside the capture threads",
         cadence.func
      ));
   }
   Ok(cadence)
}

/// `request + R` loaded as an `f64` that the one `cvttsd2si` converts, compared to 60 right after
/// it, and the result's last 4-byte store taking the converted rate through `cmov`s.
fn cadence_shape(ix: &Index<'_>, func: Func<'_>) -> Option<Cadence> {
   let steps = func.steps();
   let by_out = copies(ix.isa, &steps, arg(ix, 0).ok()?);
   let by_request = copies(ix.isa, &steps, arg(ix, 1).ok()?);
   let caller_saved = ix.isa.caller_saved();
   let loads_f64 = |step: &Step, reg: Reg| {
      matches!(step.native, Native::X86(Mnemonic::Movq | Mnemonic::Movsd))
         && x86(ix, step).is_some_and(|insn| {
            insn.op0_register().is_xmm()
               && mem(&insn, 1).is_some_and(|src| src.base == reg && src.disp == 0 && !src.indexed)
         })
   };
   let requests = steps.iter().enumerate().filter_map(|(index, step)| {
      let Op::Offset { reg, base, offset } = step.op else {
         return None;
      };
      if !has(by_request[index], base) {
         return None;
      }
      // The pointer counts until something overwrites it.
      let later = &steps[index + 1..];
      let kept = later
         .iter()
         .position(|step| {
            has(step.writes, reg) || (flow::calls(step) && has(caller_saved, reg))
         })
         .unwrap_or(later.len());
      let load = later[..kept].iter().position(|step| loads_f64(step, reg))?;
      Some((field(offset)?, index + 1 + load))
   });
   let (request_fps, load) = only(requests)?;
   let converts = steps
      .iter()
      .enumerate()
      .filter(|(_, step)| matches!(step.native, Native::X86(Mnemonic::Cvttsd2si)))
      .map(|(index, _)| index)
      .collect::<Vec<_>>();
   let &[convert] = converts.as_slice() else {
      return None;
   };
   let rate = gpr(x86(ix, &steps[convert])?.op0_register())?;
   let clamps = steps.get(convert + 1).is_some_and(|step| {
      step.op
         == Op::Cmp {
            reg:   rate,
            value: PRESET_MAX_FPS,
         }
   });
   let stores = steps
      .iter()
      .enumerate()
      .zip(&by_out)
      .filter_map(|((index, step), &held)| match step.op {
         Op::Store {
            value,
            base,
            offset,
            size: 4,
         } if has(held, base) => {
            let reg = match value {
               Value::Reg(reg) => Some(reg),
               Value::Imm(_) => None,
            };
            Some((field(offset)?, index, reg))
         },
         _ => None,
      })
      .collect::<Vec<_>>();
   let fps = stores.iter().map(|&(at, ..)| at).max()?;
   let at_fps = stores.iter().filter(|&&(at, ..)| at == fps).map(|&(_, index, reg)| (index, reg));
   let (store, Some(value)) = only(at_fps)? else {
      return None;
   };
   (load < convert
      && feeds(ix, &steps[load..=convert])
      && clamps
      && convert < store
      && traces_to(ix, &steps[convert..=store], rate, value)
      && fps.checked_add(4) == Some(CADENCE_BYTES))
   .then_some(Cadence {
      func: func.start,
      request_fps,
      fps,
   })
}

/// Whether the value the last of `steps` stores from `value` is what the first wrote to `rate`,
/// passed on through moves and `cmov`s, with only constants on the other paths.
fn traces_to(ix: &Index<'_>, steps: &[Step], rate: Reg, value: Reg) -> bool {
   let Some((_, between)) = steps.split_last() else {
      return false;
   };
   let Some((_, between)) = between.split_first() else {
      return false;
   };
   let mut live = 1_u32 << value;
   for step in between.iter().rev() {
      if flow::calls(step) && live & ix.isa.caller_saved() != 0 {
         return false;
      }
      if step.writes & live == 0 {
         continue;
      }
      match step.op {
         Op::Imm { reg, .. } => live &= !(1 << reg),
         Op::Move { dst, src } => live = (live & !(1 << dst)) | 1 << src,
         _ if conditional_move(ix, step) => {
            let Some(src) = x86(ix, step).and_then(|insn| gpr(insn.op1_register())) else {
               return false;
            };
            live |= 1 << src;
         },
         _ => return false,
      }
   }
   // Every other path to the store set a constant.
   live == 1 << rate
}

/// Whether the `f64` the first of `steps` loads is what the conversion ending them reads:
/// through vector instructions computing from it, and calls that take and return a double in
/// `xmm0` without touching memory (Rust's rounding, on 0.1.0.2208).
fn feeds(ix: &Index<'_>, steps: &[Step]) -> bool {
   let Some((first, rest)) = steps.split_first() else {
      return false;
   };
   let Some((convert, between)) = rest.split_last() else {
      return false;
   };
   let (Some(load), Some(convert)) = (x86(ix, first), x86(ix, convert)) else {
      return false;
   };
   let xmm0 = Register::XMM0.full_register();
   let mut derived = BTreeSet::from([load.op0_register().full_register()]);
   let mut info = InstructionInfoFactory::new();
   for step in between {
      if flow::calls(step) {
         let rounds = derived.contains(&xmm0)
            && matches!(step.op, Op::Call(target) if pure_double(ix, target));
         // Win64 callees keep xmm6 to xmm15 and may change the rest.
         derived.retain(|reg| reg.number() >= Register::ZMM6.number());
         if rounds {
            derived.insert(xmm0);
         }
         continue;
      }
      let Some(insn) = x86(ix, step) else {
         return false;
      };
      let used = info.info(&insn).used_registers();
      let from = used
         .iter()
         .any(|u| reads(u.access()) && derived.contains(&u.register().full_register()));
      for written in used.iter().filter(|u| writes(u.access())) {
         let reg = written.register().full_register();
         if !reg.is_zmm() {
            continue;
         }
         if from {
            derived.insert(reg);
         } else {
            derived.remove(&reg);
         }
      }
   }
   convert.op1_kind() == OpKind::Register
      && derived.contains(&convert.op1_register().full_register())
}

/// A function of the double in `xmm0` returned in `xmm0`: it reads `xmm0` first, writes it,
/// and calls and stores nothing on any path. Such leaves have no unwind data, so their code is
/// walked from `at` along its branches.
fn pure_double(ix: &Index<'_>, at: usize) -> bool {
   const MOST: usize = 64;
   let xmm0 = Register::XMM0.full_register();
   let mut info = InstructionInfoFactory::new();
   let mut todo = vec![at];
   let mut seen = BTreeSet::new();
   let (mut steps, mut returns, mut sets) = (0, false, false);
   while let Some(block) = todo.pop() {
      if !seen.insert(block) {
         continue;
      }
      for step in op::decode_head(ix.image, ix.isa, block, block.saturating_add(0x100), MOST) {
         steps += 1;
         let Some(insn) = x86(ix, &step) else {
            return false;
         };
         let facts = info.info(&insn);
         let stores = facts.used_memory().iter().any(|m| writes(m.access()));
         let used = facts.used_registers();
         let touches = |want: fn(OpAccess) -> bool| {
            used.iter().any(|u| u.register().full_register() == xmm0 && want(u.access()))
         };
         if step.at == at && !touches(reads) {
            return false;
         }
         sets |= touches(writes);
         if steps > MOST || flow::calls(&step) || stores {
            return false;
         }
         match step.op {
            Op::Branch(target) => todo.push(target),
            Op::Jump(target) => {
               todo.push(target);
               break;
            },
            Op::Ret => {
               returns = true;
               break;
            },
            // An indirect jump leaves the walk.
            Op::Other if matches!(step.native, Native::X86(Mnemonic::Jmp)) => return false,
            _ => {},
         }
      }
   }
   returns && sets
}

/// A `cmov` from a register, which keeps the destination or takes the source.
fn conditional_move(ix: &Index<'_>, step: &Step) -> bool {
   matches!(
      step.native,
      Native::X86(
         Mnemonic::Cmova
            | Mnemonic::Cmovae
            | Mnemonic::Cmovb
            | Mnemonic::Cmovbe
            | Mnemonic::Cmove
            | Mnemonic::Cmovg
            | Mnemonic::Cmovge
            | Mnemonic::Cmovl
            | Mnemonic::Cmovle
            | Mnemonic::Cmovne
            | Mnemonic::Cmovno
            | Mnemonic::Cmovnp
            | Mnemonic::Cmovns
            | Mnemonic::Cmovo
            | Mnemonic::Cmovp
            | Mnemonic::Cmovs
      )
   ) && x86(ix, step).is_some_and(|insn| insn.op1_kind() == OpKind::Register)
}

/// The display capturer, which a whole-screen share uses.
pub fn capture(ix: &Index<'_>) -> Found<Capture> {
   capturer(ix, DISPLAY_START, "display")
}

/// The window capturer, which a single-window share uses.
pub fn window_capture(ix: &Index<'_>) -> Found<Capture> {
   capturer(ix, WINDOW_START, "window")
}

fn capturer(ix: &Index<'_>, start_failed: &[u8], what: &str) -> Found<Capture> {
   only_windows(ix)?;
   let start = ix
      .literal(start_failed)
      .one(&format!("{what} capture start"))?
      .start;
   // A trait method, reached only through the capturer's vtable.
   let slots = ix.image.pointers_to(start);
   let &[slot] = slots.as_slice() else {
      return Err(format!("{what} capture start is in {} vtables", slots.len()));
   };
   if !ix.call_sites(start).is_empty() {
      return Err(format!("{what} capture start {start:#x} is called directly"));
   }
   // `set_frame_rate` is the method after `start`.
   let rate = ix
      .image
      .read_usize(slot + 8)
      .ok_or_else(|| format!("{what} capture vtable ends at start"))?;
   let Session {
      offset: session,
      tag,
      helper,
   } = func_within(ix, rate, 0x400)
      .and_then(|func| session_shape(ix, func))
      .ok_or_else(|| format!("{what} capture set_frame_rate {rate:#x} checks no session"))?;
   let Interval { com, ticks } = func_within(ix, helper, 0x100)
      .and_then(|func| interval_shape(ix, func))
      .ok_or_else(|| format!("{what} capture interval helper {helper:#x} does not match"))?;
   // The runtime reads the tag byte, then the 8-byte COM pointer, which must end before it.
   if tag >= 0x400 || com.checked_add(8).is_none_or(|end| end > tag) || ticks == 0 {
      return Err(format!(
         "{what} capture session +{session:#x} tag +{tag:#x} com +{com:#x} ticks {ticks} is \
          implausible"
      ));
   }
   // The start detour reads the session from `start`'s second argument, as `start` does.
   let steps = ix.func(start)?.head(64);
   let by_capturer = copies(ix.isa, &steps, arg(ix, 1)?);
   let reads_tag = steps.iter().zip(&by_capturer).any(|(step, &held)| {
      matches!(step.op, Op::Load { base, offset, size: 1, .. }
         if has(held, base) && field(offset) == Some(session + tag))
   });
   if !reads_tag {
      return Err(format!("{what} capture start {start:#x} reads no session tag"));
   }
   Ok(Capture {
      start,
      set_frame_rate: rate,
      session,
      session_tag: tag,
      session_com: com,
      interval_ticks: ticks,
   })
}

/// Where `set_frame_rate` finds the capturer's session, its tag inside it, and the helper that
/// sets the interval.
struct Session {
   offset: usize,
   tag:    usize,
   helper: usize,
}

/// `cmp byte [capturer+T], 2`, then `capturer + S` passed to a helper, with the tag at `T - S`.
fn session_shape(ix: &Index<'_>, func: Func<'_>) -> Option<Session> {
   let first = arg(ix, 0).ok()?;
   let steps = func.steps();
   let by_capturer = copies(ix.isa, &steps, first);
   let tag = only((0..steps.len().saturating_sub(1)).filter_map(|index| {
      let Op::Load {
         reg,
         base,
         offset,
         size: 1,
      } = steps[index].op
      else {
         return None;
      };
      (has(by_capturer[index], base) && steps[index + 1].op == (Op::Cmp { reg, value: 2 }))
         .then(|| field(offset))?
   }))?;
   // Each `capturer + S` that the next call takes as its first argument.
   let passed = steps.iter().enumerate().filter_map(|(index, step)| {
      let Op::Offset { reg, base, offset } = step.op else {
         return None;
      };
      if !has(by_capturer[index], base) {
         return None;
      }
      let rest = &steps[index + 1..];
      let by_session = copies(ix.isa, rest, reg);
      // The first call of any kind, which must be a direct one taking the address.
      let (call, &held) = rest.iter().zip(&by_session).find(|(step, _)| flow::calls(step))?;
      let Op::Call(helper) = call.op else {
         return None;
      };
      has(held, first).then_some((field(offset)?, helper))
   });
   let (session, helper) = only(passed)?;
   Some(Session {
      offset: session,
      tag: tag.checked_sub(session)?,
      helper,
   })
}

/// The session's COM pointer and the interval's numerator.
struct Interval {
   com:   usize,
   ticks: u32,
}

/// Phoenix's interval helper: `session += com`, then `ticks` loaded and divided by the rate.
fn interval_shape(ix: &Index<'_>, func: Func<'_>) -> Option<Interval> {
   // The session pointer, which no address in the image can be.
   const SESSION: Val = Val::Addr(0);
   let first = arg(ix, 0).ok()?;
   let steps = func.steps();
   let mut found = Vec::new();
   // The walk follows branches, so an error path that reuses the register before the add
   // doesn't reach it.
   flow::walk_seeded(ix.isa, &steps, &[(first, SESSION)], |index, step, regs| {
      let Op::Offset { reg, base, offset } = step.op else {
         return;
      };
      if reg != base || regs[usize::from(base)] != SESSION {
         return;
      }
      let run = &steps[index + 1..steps.len().min(index + 4)];
      let Some(Op::Imm { reg: ticks, value }) = run.first().map(|step| step.op) else {
         return;
      };
      let divides = run[1..]
         .iter()
         .any(|step| matches!(step.native, Native::X86(Mnemonic::Div)));
      if ticks == ix.isa.ret() && divides {
         found.push((field(offset), u32::try_from(value).ok()));
      }
   });
   let (Some(com), Some(ticks)) = only(found)? else {
      return None;
   };
   Some(Interval { com, ticks })
}

pub fn codecs(ix: &Index<'_>) -> Found<Codecs> {
   only_windows(ix)?;
   let caller = ix.literal(CODECS_CALLER).one("codec offer caller")?;
   if caller.size() > 0x1000 {
      return Err(format!("codec offer caller {:#x} is {:#x} bytes", caller.start, caller.size()));
   }
   let found = builder_calls(ix, caller)?;
   let [builder] = found.as_slice() else {
      return Err(format!("codec list builder matched {} calls", found.len()));
   };
   called_with_out(ix, builder.build, "codec list builder")?;
   let entry = func_within(ix, builder.check, 0x200)
      .and_then(|func| encodable_shape(ix, func))
      .ok_or_else(|| format!("codec check {:#x} has no codec entry layout", builder.check))?;
   let caps = builder
      .frees
      .iter()
      .filter_map(|&drop| list_cap(ix, drop, builder.list_ptr, entry.stride));
   let list_cap = only(caps)
      .filter(|&cap| cap != builder.list_len && cap != builder.list_ptr)
      .ok_or_else(|| format!("codec list from {:#x} is freed by no single drop", builder.build))?;
   Ok(Codecs {
      build: builder.build,
      list_ptr: builder.list_ptr,
      list_len: builder.list_len,
      list_cap,
      stride: entry.stride,
      name: entry.name,
      kind: entry.kind,
      encode: entry.encode,
   })
}

/// A `build(&out, connection)` call, the check that reads the list back from `out`, and the
/// later calls that take `&out`, one of them its drop.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Builder {
   build:    usize,
   check:    usize,
   list_ptr: usize,
   list_len: usize,
   frees:    Vec<usize>,
}

/// A call in the offer caller and its first three arguments.
struct Call {
   target:     usize,
   args:       [Val; 3],
   connection: bool,
}

/// Each `build(&out, connection)` followed by a call to the next callee, the check, that reads
/// the built list back from `out` as its pointer and length.
fn builder_calls(ix: &Index<'_>, caller: Func<'_>) -> Found<Vec<Builder>> {
   let args = [arg(ix, 0)?, arg(ix, 1)?, arg(ix, 2)?];
   let steps = caller.steps();
   let by_connection = copies(ix.isa, &steps, args[1]);
   let mut calls = Vec::new();
   flow::walk(ix.isa, &steps, |index, step, regs| {
      if let Op::Call(target) = step.op {
         calls.push(Call {
            target,
            args: args.map(|reg| regs[usize::from(reg)]),
            connection: has(by_connection[index], args[1]),
         });
      }
   });
   let mut found = BTreeSet::new();
   for (nth, call) in calls.iter().enumerate() {
      let (Val::Stack(list), true) = (call.args[0], call.connection) else {
         continue;
      };
      let Some(check) = calls.get(nth + 1).map(|next| next.target) else {
         continue;
      };
      let at = |val: Val| match val {
         Val::Spilled { slot, bias: 0 } => field(slot.checked_sub(list)?),
         _ => None,
      };
      let frees = calls[nth + 1..]
         .iter()
         .filter(|later| {
            later.args[0] == Val::Stack(list) && ![call.target, check].contains(&later.target)
         })
         .map(|later| later.target)
         .collect::<BTreeSet<_>>();
      for read in calls[nth + 1..].iter().filter(|later| later.target == check) {
         if let (Some(ptr), Some(len)) = (at(read.args[1]), at(read.args[2]))
            && ptr.checked_add(8) == Some(len)
            && len < STRING_BYTES
         {
            found.insert(Builder {
               build: call.target,
               check,
               list_ptr: ptr,
               list_len: len,
               frees: frees.iter().copied().collect(),
            });
         }
      }
   }
   Ok(found.into_iter().collect())
}

/// A codec entry's size and the offsets [`Codecs`] carries for it.
struct Entry {
   stride: usize,
   name:   usize,
   kind:   usize,
   encode: usize,
}

/// The check "has an encodable video codec named X": `shl len, S` for the stride, the stride
/// added per entry, `entry + K` passed to the comparison with "video", the name's text loaded
/// into the first two argument registers, and `cmp byte [list+i+E], 1`.
fn encodable_shape(ix: &Index<'_>, func: Func<'_>) -> Option<Entry> {
   let [first, second, third] = [arg(ix, 0).ok()?, arg(ix, 1).ok()?, arg(ix, 2).ok()?];
   let steps = func.steps();
   let by_list = copies(ix.isa, &steps, second);
   let by_len = copies(ix.isa, &steps, third);
   let shift = only(steps.iter().zip(&by_len).filter_map(|(step, &held)| {
      if !matches!(step.native, Native::X86(Mnemonic::Shl)) {
         return None;
      }
      let insn = x86(ix, step)?;
      (insn.op1_kind() == OpKind::Immediate8 && has(held, gpr(insn.op0_register())?))
         .then(|| insn.immediate(1))
   }))?;
   // The hook refuses entries over 0x400 bytes, so the locator does too.
   let stride = 1usize.checked_shl(u32::try_from(shift).ok().filter(|&s| s <= 10)?)?;
   let advances = steps.iter().any(|step| match step.op {
      Op::Offset { reg, base, offset } if reg == base => field(offset) == Some(stride),
      _ => false,
   });
   // `entry + K` and the comparison it is passed to: the first call after it, direct, with the
   // first argument register untouched in between.
   let compared = steps.iter().enumerate().zip(&by_list).filter_map(|((index, step), &held)| {
      let Op::Offset { reg, base, offset } = step.op else {
         return None;
      };
      if reg != first || !has(held, base) {
         return None;
      }
      let after = &steps[index + 1..];
      let call = after.iter().position(flow::calls)?;
      let Op::Call(compare) = after[call].op else {
         return None;
      };
      if after[..call].iter().any(|step| has(step.writes, first)) {
         return None;
      }
      Some((field(offset)?, compare))
   });
   let (kind, compare) = only(compared)?;
   let text = |into: Reg| {
      only(steps.iter().zip(&by_list).filter_map(|(step, &held)| match step.op {
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if reg == into && has(held, base) => field(offset),
         _ => None,
      }))
   };
   let (name, name_len) = (text(first)?, text(second)?);
   let encode = only(steps.iter().zip(&by_list).filter_map(|(step, &held)| {
      if !matches!(step.native, Native::X86(Mnemonic::Cmp)) {
         return None;
      }
      let insn = x86(ix, step)?;
      let entry = mem(&insn, 0)?;
      (entry.indexed
         && has(held, entry.base)
         && insn.memory_index_scale() == 1
         && insn.memory_size().size() == 1
         && insn.op1_kind() == OpKind::Immediate8
         && insn.immediate(1) == 1)
         .then(|| field(entry.disp))?
   }))?;
   let kind = kind.checked_add(compared_text(ix, compare)?)?;
   (advances
      && name.checked_add(8) == Some(name_len)
      && kind.checked_add(16)? <= stride
      && name_len.checked_add(8)? <= stride
      && encode < stride
      && !(name..name + 16).contains(&encode)
      && !(kind..kind + 16).contains(&encode))
      .then_some(Entry {
         stride,
         name,
         kind,
         encode,
      })
}

/// Where the comparison reads its first argument's text: the pointer it passes on as the first
/// argument and the length 8 bytes after it that it passes as the third, as a `String`'s are.
fn compared_text(ix: &Index<'_>, compare: usize) -> Option<usize> {
   let [first, third] = [arg(ix, 0).ok()?, arg(ix, 2).ok()?];
   let steps = func_within(ix, compare, 0x100)?.head(16);
   let by_text = copies(ix.isa, &steps, first);
   let load = |into: Reg| {
      only(steps.iter().zip(&by_text).filter_map(|(step, &held)| match step.op {
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if reg == into && has(held, base) => field(offset),
         _ => None,
      }))
   };
   let (ptr, len) = (load(first)?, load(third)?);
   (ptr.checked_add(8) == Some(len) && len.checked_add(8)? <= STRING_BYTES).then_some(ptr)
}

/// The offset of the list's capacity, from a drop of `&out` that tail-jumps to a thunk passing
/// the entry size to Rust's raw vector free, which multiplies a word of the list by it and frees
/// the pointer at `ptr`.
fn list_cap(ix: &Index<'_>, drop: usize, ptr: usize, stride: usize) -> Option<usize> {
   let [out, size] = [arg(ix, 0).ok()?, arg(ix, 2).ok()?];
   let steps = func_within(ix, drop, 0x100)?.steps();
   let by_out = copies(ix.isa, &steps, out);
   let (Op::Jump(thunk), &held) = (steps.last()?.op, by_out.last()?) else {
      return None;
   };
   if !has(held, out) {
      return None;
   }
   // The thunk is no function of its own, so it is decoded from its address.
   let thunk = op::decode_head(ix.image, ix.isa, thunk, thunk.checked_add(0x20)?, 3);
   let [set, other, jump] = thunk.as_slice() else {
      return None;
   };
   let Op::Jump(free) = jump.op else {
      return None;
   };
   let sized = [set, other].iter().any(|step| match step.op {
      Op::Imm { reg, value } => reg == size && usize::try_from(value).ok() == Some(stride),
      _ => false,
   });
   let only_sets = [set, other]
      .iter()
      .all(|step| matches!(step.op, Op::Imm { reg, .. } if reg != out));
   if !sized || !only_sets {
      return None;
   }
   let steps = func_within(ix, free, 0x100)?.steps();
   let by_vec = copies(ix.isa, &steps, out);
   let by_size = copies(ix.isa, &steps, size);
   let loads = |index: usize| match steps[index].op {
      Op::Load {
         reg,
         base,
         offset,
         size: 8,
      } if has(by_vec[index], base) => Some((reg, field(offset)?)),
      _ => None,
   };
   let frees_ptr = (0..steps.len()).any(|index| loads(index).is_some_and(|(_, at)| at == ptr));
   let caps = (0..steps.len()).filter_map(|index| {
      let (word, at) = loads(index)?;
      let later = &steps[index + 1..];
      let kept = later
         .iter()
         .position(|step| {
            has(step.writes, word) || (flow::calls(step) && has(ix.isa.caller_saved(), word))
         })
         .unwrap_or(later.len());
      // `imul word, size` is the first write to the word after its load.
      let imul = index + 1 + kept;
      let scaled = steps.get(imul).is_some_and(|step| {
         matches!(step.native, Native::X86(Mnemonic::Imul))
            && x86(ix, step).is_some_and(|insn| {
               let by = gpr(insn.op1_register());
               insn.op_count() == 2
                  && gpr(insn.op0_register()) == Some(word)
                  && insn.op1_kind() == OpKind::Register
                  && by.is_some_and(|by| has(by_size[imul], by))
            })
      });
      scaled.then_some(at)
   });
   let cap = only(caps)?;
   (frees_ptr && cap != ptr && cap.checked_add(8)? <= STRING_BYTES).then_some(cap)
}
