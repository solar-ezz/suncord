//! Where Desktop Phoenix (`Discord.exe` on Windows, `discord-phoenix` on
//! Linux) keeps what the runtime patches.
//!
//! Found from strings, call graphs and instruction shapes, never fixed
//! addresses. The runtime installs from these, and `sigscan check` runs them on
//! a new build before anyone ships against it.
//!
//! Both builds compile the same Rust, so every locator runs on both. What
//! differs is isolated here: argument registers and prologues come from the
//! image's [`Abi`], and [`call_target`] follows the GOT calls ELF builds make.

use std::sync::{
   Arc,
   Mutex,
   PoisonError,
};

use phoenix_hook::{
   image::Image,
   pattern::Pattern,
   x86::{
      Abi,
      Register,
      call_target,
   },
};

use crate::{
   Found,
   one,
};

/// Win64 `MessageRow::render` and `build_message_body` prologue: 8 pushes and
/// `mov eax, imm32`, before `call __chkstk`.
const ROW_PROLOGUE: Pattern = Pattern::new("55 41 57 41 56 41 55 41 54 56 57 53 B8 ?? ?? ?? ??");
const ROW_PROLOGUE_LEN: usize = 17;
/// Win64 `host::section`, `WindowRoot::render`, and `Store::delete_message`
/// prologue: 8 pushes and `sub rsp, imm32`.
const FRAME_PROLOGUE: Pattern =
   Pattern::new("55 41 57 41 56 41 55 41 54 56 57 53 48 81 EC ?? ?? ?? ??");
const FRAME_PROLOGUE_LEN: usize = 19;

/// GPUI's Windows restart script.
pub const WINDOWS_RESTART_SCRIPT: &str = r#"
            $pidToWaitFor = $env:ZED_RESTART_PID
            $exePath = $env:ZED_RESTART_EXECUTABLE
            $argumentList = $env:ZED_RESTART_ARGUMENTS

            [Environment]::SetEnvironmentVariable("ZED_RESTART_PID", $null)
            [Environment]::SetEnvironmentVariable("ZED_RESTART_EXECUTABLE", $null)
            [Environment]::SetEnvironmentVariable("ZED_RESTART_ARGUMENTS", $null)

            while ($true) {
                $process = Get-Process -Id $pidToWaitFor -ErrorAction SilentlyContinue
                if (-not $process) {
                    if ([string]::IsNullOrEmpty($argumentList)) {
                        Start-Process -FilePath $exePath
                    } else {
                        Start-Process -FilePath $exePath -ArgumentList $argumentList
                    }
                    break
                }
                Start-Sleep -Seconds 0.1
            }
            "#;

pub fn windows_restart_script(image: &Image<'_>) -> Found<usize> {
   one(
      "Windows restart script",
      &image.find_data(WINDOWS_RESTART_SCRIPT.as_bytes()),
   )
}

/// A function entry [`Image::hook_entry`] can displace: whole instructions
/// with no RIP-relative operand, at least 14 bytes.
#[derive(Clone, Copy, Debug)]
pub struct Prologue {
   pub pattern: Pattern,
   pub len:     usize,
}

impl Prologue {
   #[must_use]
   pub fn at(self, image: &Image<'_>, func: usize) -> bool {
      image
         .read(func, self.len)
         .is_some_and(|head| self.pattern.find_in(head).first() == Some(&0))
   }
}

/// The prologues locators tell functions apart by.
#[derive(Clone, Copy)]
pub struct Prologues {
   /// `MessageRow::render`, `build_message_body` and `MessageContextMenu`.
   pub row:   Prologue,
   /// `host::section`, `Workspace::render_overlays`, `Store::delete_message`
   /// and `ReqwestTransport::send`.
   pub frame: Prologue,
}

impl Prologues {
   /// Win64 saves `rsi` and `rdi` too, and probes frames over a page with
   /// `__chkstk`. System V probes them inline after the same `sub rsp`.
   #[must_use]
   pub const fn of(abi: Abi) -> Self {
      const SYSV_FRAME: Prologue = Prologue {
         pattern: Pattern::new("55 41 57 41 56 41 55 41 54 53 48 81 EC ?? ?? ?? ??"),
         len:     17,
      };
      match abi {
         Abi::Win64 => {
            Self {
               row:   Prologue {
                  pattern: ROW_PROLOGUE,
                  len:     ROW_PROLOGUE_LEN,
               },
               frame: Prologue {
                  pattern: FRAME_PROLOGUE,
                  len:     FRAME_PROLOGUE_LEN,
               },
            }
         },
         Abi::SysV => {
            Self {
               row:   SYSV_FRAME,
               frame: SYSV_FRAME,
            }
         },
      }
   }
}

/// The 3-bit register number and its REX extension bit.
fn reg(register: Register) -> (u8, u8) {
   let number = u8::try_from(register.number()).unwrap_or(0);
   (number & 7, number >> 3 & 1)
}

/// `mov r32, imm32`, up to the immediate.
fn mov_imm32(register: Register) -> Vec<u8> {
   match reg(register) {
      (number, 0) => vec![0xB8 | number],
      (number, _) => vec![0x41, 0xB8 | number],
   }
}

/// The two ways a register gets a small constant: `mov r32, imm32`, and
/// `push imm8; pop r64`, which size-optimized builds prefer.
pub(crate) fn imm_loads(register: Register, value: u8) -> [Vec<u8>; 2] {
   let mut mov = mov_imm32(register);
   mov.extend([value, 0, 0, 0]);
   let pop = match reg(register) {
      (number, 0) => vec![0x6A, value, 0x58 | number],
      (number, _) => vec![0x6A, value, 0x41, 0x58 | number],
   };
   [mov, pop]
}

/// What the runtime fixes at compile time. Every Mana and GPUI struct it builds
/// is decoded from the binary instead, and must fit the scratch buffer it is
/// built in.
pub mod layout {
   /// Bytes reserved for a `gpui::Div`, which is moved by value everywhere.
   pub const DIV_CAP: usize = 0x100;
   /// Bytes reserved for a `mana_gpui::components::motion::effects::ScaleFade`.
   pub const SCALE_FADE_CAP: usize = 0x200;
   /// Bytes reserved for each other Mana struct (`Switch`, `Button`, `Modal`,
   /// `TextInput`, `TextArea`, `MenuItem`).
   pub const SCRATCH_CAP: usize = 0x800;
   /// Bytes reserved for a `gpui::Svg`: its `Interactivity`, paths and
   /// transformation.
   pub const SVG_CAP: usize = 0x800;
   /// Bytes reserved for a `gpui::Img`: its `Interactivity`, source and
   /// image style.
   pub const IMG_CAP: usize = 0x800;
   /// `gpui::AnyElement`, a boxed element and its vtable.
   pub const ANY_ELEMENT: usize = 0x20;
   /// `gpui::Entity<T>`: id, `Weak` and `TypeId`.
   pub const ENTITY: usize = 0x20;
   /// `MenuItem::Separator`, a variant with no payload.
   pub const MENU_ITEM_SEPARATOR_TAG: u64 = 4;
}

/// Code references as `target << 32 | site` RVAs sorted by target: every
/// [`call_target`] into code, or every RIP-relative `lea`. One pass replaces a
/// `.text` scan per lookup, about a second each on `Discord.exe`.
struct RefIndex {
   key:  (usize, usize),
   base: usize,
   refs: Vec<u64>,
}

static CALLS: Mutex<Option<Arc<RefIndex>>> = Mutex::new(None);
static LEAS: Mutex<Option<Arc<RefIndex>>> = Mutex::new(None);

/// The shared index in `cache` for `image`, built on first use from the
/// `(site, target)` pairs `refs` finds in each executable segment.
fn ref_index(
   image: &Image<'_>,
   cache: &Mutex<Option<Arc<RefIndex>>>,
   refs: impl Fn(usize, &[u8], &mut dyn FnMut(usize, usize)),
) -> Arc<RefIndex> {
   let base = image
      .segments
      .iter()
      .map(|segment| segment.addr)
      .min()
      .unwrap_or(0);
   let code_len = image
      .segments
      .iter()
      .filter(|segment| segment.executable)
      .map(|segment| segment.bytes.len())
      .sum();
   let key = (base, code_len);
   let mut cached = cache.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some(index) = cached.as_ref().filter(|index| index.key == key) {
      return Arc::clone(index);
   }
   let rva = |addr: usize| {
      addr
         .checked_sub(base)
         .and_then(|rva| u32::try_from(rva).ok())
         .map(u64::from)
   };
   let mut all = Vec::new();
   for segment in image.segments.iter().filter(|segment| segment.executable) {
      refs(segment.addr, &segment.bytes, &mut |site, target| {
         if let (Some(target), Some(site)) = (rva(target), rva(site)) {
            all.push(target << 32 | site);
         }
      });
   }
   all.sort_unstable();
   let index = Arc::new(RefIndex {
      key,
      base,
      refs: all,
   });
   *cached = Some(Arc::clone(&index));
   index
}

/// Every `lea r, [rip + disp32]`, any REX.
fn lea_index(image: &Image<'_>) -> Arc<RefIndex> {
   ref_index(image, &LEAS, |addr, bytes, push| {
      for pos in memchr::memchr_iter(0x8D, bytes) {
         let (Some(&rex), Some(&modrm), Some(disp)) = (
            pos.checked_sub(1).and_then(|at| bytes.get(at)),
            bytes.get(pos + 1),
            bytes.get(pos + 2..pos + 6),
         ) else {
            continue;
         };
         if rex & 0xF0 != 0x40 || modrm & 0xC7 != 0x05 {
            continue;
         }
         let disp = i32::from_le_bytes([disp[0], disp[1], disp[2], disp[3]]);
         if let Some(target) = (addr + pos + 6).checked_add_signed(disp as isize) {
            push(addr + pos - 1, target);
         }
      }
   })
}

/// Frees the shared indexes once every locator has run.
pub fn release_call_index() {
   *CALLS.lock().unwrap_or_else(PoisonError::into_inner) = None;
   *LEAS.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

impl RefIndex {
   /// The sites referencing a target in `targets`, as `(site, target)` in
   /// target then site order.
   fn range(&self, targets: std::ops::RangeInclusive<usize>) -> Vec<(usize, usize)> {
      let rva = |addr: usize| {
         u64::try_from(addr.saturating_sub(self.base))
            .unwrap_or(u64::MAX)
            .min(u64::from(u32::MAX))
      };
      let (low, high) = (rva(*targets.start()), rva(*targets.end()));
      if *targets.end() < self.base {
         return Vec::new();
      }
      let start = self.refs.partition_point(|&r| r >> 32 < low);
      let end = self.refs.partition_point(|&r| r >> 32 <= high);
      self.refs[start..end]
         .iter()
         .map(|&r| {
            (
               self.base + (r & 0xFFFF_FFFF) as usize,
               self.base + (r >> 32) as usize,
            )
         })
         .collect()
   }

   /// The sites referencing `target`, in address order.
   fn sites(&self, target: usize) -> impl Iterator<Item = usize> {
      self
         .range(target..=target)
         .into_iter()
         .map(|(site, _)| site)
   }
}

/// Starts of the `lea reg, [rip + target]` instructions, in address order.
pub(crate) fn lea_refs(image: &Image<'_>, target: usize) -> Vec<usize> {
   lea_index(image).sites(target).collect()
}

/// The distinct code targets of calls in `[start, end)`.
pub(crate) fn callees(image: &Image<'_>, start: usize, end: usize) -> Vec<usize> {
   let Some(bytes) = image.read(start, end.saturating_sub(start)) else {
      return Vec::new();
   };
   let mut out = Vec::new();
   for idx in 0..bytes.len() {
      if let Some((_, target)) = call_target(image, &bytes[idx..], start + idx)
         && image.is_code(target)
         && !out.contains(&target)
      {
         out.push(target);
      }
   }
   out
}

/// Where the runtime makes the `surfaces` notification provider decline.
///
/// On System V, `client_access::enforced`'s start, to return false. On Win64,
/// where that leaf is not confirmed, the `movzx eax, cl` in the predicate's
/// kind mapping, to zero; the `cmove eax, esi` after it moves an `esi` zeroed
/// on entry.
pub fn notification_gate(image: &Image<'_>) -> Found<usize> {
   /// `client_access::enforced`: `push rax; mov eax, state; add rax, [rdi];
   /// mov rdi, rax; call read; mov al, [rax + flag]; xor al, 1; pop rcx; ret`.
   const ENFORCED: Pattern = Pattern::new(
      "50 B8 ?? ?? ?? ?? 48 03 07 48 89 C7 FF 15 ?? ?? ?? ?? 8A 80 ?? ?? ?? ?? 34 01 59 C3",
   );
   /// The predicate's kind-mapping; its `movzx eax, cl` is at offset 9.
   const MAP: Pattern = Pattern::new("3C 01 B1 02 80 D9 00 3C 02 0F B6 C1 0F 44 C6");

   match Abi::of(image) {
      Abi::Win64 => Ok(one("notification gate", &image.scan(MAP))? + 9),
      Abi::SysV => one("notification gate", &image.scan(ENFORCED)),
   }
}

/// How many bytes of `func`'s opening `Image::hook_entry` moves to a
/// trampoline, or why it cannot.
pub fn entry_moved(image: &Image<'_>, func: usize) -> Found<usize> {
   phoenix_hook::x86::displaced(image, func)
      .map(|displaced| displaced.iter().map(iced_x86::Instruction::len).sum())
      .map_err(|err| format!("{func:#x}: {err}"))
}

/// Discord's own GPUI and Mana builders the settings page calls.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Gpui {
   /// The `Location` `div_new` takes, a static in `.rdata`.
   pub caller_loc:       usize,
   pub div_new:          usize,
   pub div_flex:         usize,
   pub div_flex_col:     usize,
   pub div_style_mut:    usize,
   pub div_child_div:    usize,
   pub div_child_button: usize,
   pub div_into_any:     usize,
   pub div_push_any:     Option<usize>,
   pub str_into_any:     Option<usize>,
   pub text_block:       usize,
   pub switch_new:       usize,
   pub switch_into_div:  usize,
   pub button_new:       usize,
   pub action_row:       usize,
   pub alloc_or_oom:     usize,
   /// Discord's `Switch` label, description and `on_change` setters, and a
   /// `Button::on_click`, which the layouts are read from.
   pub switch_label:     usize,
   pub switch_desc:      usize,
   pub switch_on_change: usize,
   pub button_on_click:  usize,
}

/// What the island in front of a hooked call hands its detour after the
/// callee's own arguments, and what frame slots are read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Frame {
   /// A register of the caller: `rbp`, which Win64 frames address their slots
   /// from, or a callee-saved register holding a pointer the detour reads.
   Reg(#[serde(with = "register")] Register),
   /// The caller's `rsp` at the call. System V frames address their slots
   /// from it, keeping no frame pointer.
   Stack,
}

/// A register by its `iced_x86` number, for saved locator results.
mod register {
   use iced_x86::Register;
   use serde::{
      Deserialize,
      Deserializer,
      Serializer,
      de::Error,
   };

   #[expect(
      clippy::trivially_copy_pass_by_ref,
      reason = "serde's `with` passes the field by reference"
   )]
   pub fn serialize<S: Serializer>(register: &Register, serializer: S) -> Result<S::Ok, S::Error> {
      serializer.serialize_u8(*register as u8)
   }

   pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Register, D::Error> {
      let number = u8::deserialize(deserializer)?;
      Register::values()
         .find(|register| *register as u8 == number)
         .ok_or_else(|| D::Error::custom(format!("no register {number}")))
   }
}

impl Frame {
   /// What `abi` builds address frame slots from.
   #[must_use]
   pub const fn of(abi: Abi) -> Self {
      match abi {
         Abi::Win64 => Self::Reg(Register::RBP),
         Abi::SysV => Self::Stack,
      }
   }

   /// The island code putting this into `arg`: `mov arg, reg`, or `lea arg,
   /// [rsp+8]`, since the call into the island pushed a return address.
   #[must_use]
   pub fn island(self, arg: Register) -> Vec<u8> {
      let (to, to_ext) = reg(arg);
      match self {
         Self::Reg(from) => {
            let (from, from_ext) = reg(from);
            vec![0x48 | from_ext << 2 | to_ext, 0x89, 0xC0 | from << 3 | to]
         },
         Self::Stack => vec![0x48 | to_ext << 2, 0x8D, 0x44 | to << 3, 0x24, 0x08],
      }
   }

   /// The register as `disasm` prints it.
   fn base(self) -> String {
      match self {
         Self::Reg(register) => reg_name(register),
         Self::Stack => "rsp".to_owned(),
      }
   }
}

impl std::fmt::Display for Frame {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      f.write_str(&self.base())
   }
}

/// A register as `disasm` prints it, like `r8`.
fn reg_name(register: Register) -> String {
   format!("{register:?}").to_lowercase()
}

/// Decoded layout of `mana_gpui::components::motion::effects::ScaleFade` and
/// its `ElementId` field.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ScaleFadeLayout {
   pub size:               usize,
   pub child:              usize,
   pub opacity_range:      usize,
   pub label_none:         usize,
   pub element_id:         usize,
   pub element_id_tag_off: usize,
   pub element_id_tag:     u8,
   pub element_id_key:     usize,
   pub element_id_str:     usize,
   pub progress:           usize,
   pub scale_from:         usize,
   pub origin:             usize,
   pub fade:               usize,
}

/// Discord's `ScaleFade::into_any_element`, its `Location` static, and its
/// decoded struct layout.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ScaleFade {
   pub into_any:   usize,
   /// `None` where `into_any` takes no `Location` (Linux arm64).
   pub caller_loc: Option<usize>,
   pub layout:     ScaleFadeLayout,
}

pub(crate) fn validate_scale_fade_layout(layout: ScaleFadeLayout) -> Found<ScaleFadeLayout> {
   const ELEMENT_ID_SIZE: usize = 0x28;
   if !(0x40..=layout::SCALE_FADE_CAP).contains(&layout.size) {
      return Err(format!("ScaleFade size {:#x} out of bounds", layout.size));
   }
   let check_spans = |what: &str, cap: usize, spans: &[(usize, usize)]| -> Found<()> {
      for (i, &(off, len)) in spans.iter().enumerate() {
         let end = off
            .checked_add(len)
            .filter(|&end| end <= cap)
            .ok_or_else(|| format!("{what} field +{off:#x}..+{len:#x} exceeds {cap:#x}"))?;
         for &(other_off, other_len) in &spans[i + 1..] {
            let other_end = other_off.saturating_add(other_len);
            if off < other_end && other_off < end {
               return Err(format!(
                  "{what} fields +{off:#x} and +{other_off:#x} overlap"
               ));
            }
         }
      }
      Ok(())
   };
   check_spans("ElementId", ELEMENT_ID_SIZE, &[
      (layout.element_id_tag_off, 1),
      (layout.element_id_key, 8),
      (layout.element_id_str, 24),
   ])?;
   check_spans("ScaleFade", layout.size, &[
      (layout.child, layout::ANY_ELEMENT),
      (layout.opacity_range, 8),
      (layout.label_none, 1),
      (layout.element_id, ELEMENT_ID_SIZE),
      (layout.progress, 4),
      (layout.scale_from, 4),
      (layout.origin, 4),
      (layout.fade, 1),
   ])?;
   Ok(layout)
}

/// Each `lea r64, [rip + disp32]` in `code` mapped at `addr`, as (instruction,
/// target).
pub(crate) fn rip_leas(code: &[u8], addr: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
   memchr::memchr_iter(0x8D, code).filter_map(move |pos| {
      let rex = *code.get(pos.checked_sub(1)?)?;
      let modrm = *code.get(pos + 1)?;
      if rex & 0xFB != 0x48 || modrm & 0xC7 != 0x05 {
         return None;
      }
      let disp = i32::from_le_bytes(code.get(pos + 2..pos + 6)?.try_into().ok()?);
      Some((
         addr + pos - 1,
         (addr + pos + 6).checked_add_signed(disp as isize)?,
      ))
   })
}

/// Mana's icon names in id order: a `MenuItem`'s icon is the index of its
/// name in this list.
///
/// The icon table pairs each name with `icons/<Name>.svg`, and the ids are
/// the names sorted, which Discord's own menu icons (`Copy` 0x99, `Id` 0x15b,
/// `Link` 0x177, `Trash` 0x280 on 2026-11 builds) confirm. Linux builds share
/// 46 of the paths with other strings outside the table's run, so every path
/// in the image counts.
pub fn icon_names(image: &Image<'_>) -> Found<Vec<String>> {
   /// The longest name read.
   const NAME: usize = 128;
   let mut names = image
      .find_bytes_iter(b"icons/")
      .filter_map(|at| {
         let rest = image.read(at + 6, NAME)?;
         let end = rest.iter().position(|byte| !byte.is_ascii_alphanumeric())?;
         // `Name.secondary.svg` is a second layer of `Name`, with no id.
         (end > 0 && rest[end..].starts_with(b".svg"))
            .then(|| String::from_utf8_lossy(&rest[..end]).into_owned())
      })
      .collect::<Vec<_>>();
   names.sort_unstable();
   names.dedup();
   let has = |name: &str| {
      names
         .binary_search_by(|probe| probe.as_str().cmp(name))
         .is_ok()
   };
   if names.len() < 100 || !["Copy", "Id", "Link", "Trash"].into_iter().all(has) {
      return Err(format!("icon table holds {} names", names.len()));
   }
   Ok(names)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn islands_hand_over_the_frame() {
      let text = |frame: Frame, arg: Register| {
         let code = frame.island(arg);
         let lines = phoenix_hook::x86::disasm(&code, 0, usize::MAX);
         assert_eq!(lines.iter().map(|line| line.len).sum::<usize>(), code.len());
         lines
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("; ")
      };
      assert_eq!(text(Frame::Reg(Register::RBP), Register::R9), "mov r9,rbp");
      assert_eq!(text(Frame::Reg(Register::RBP), Register::R8), "mov r8,rbp");
      assert_eq!(
         text(Frame::Reg(Register::RBX), Register::RCX),
         "mov rcx,rbx"
      );
      assert_eq!(
         text(Frame::Reg(Register::R14), Register::RCX),
         "mov rcx,r14"
      );
      assert_eq!(text(Frame::Stack, Register::RCX), "lea rcx,[rsp+8]");
      assert_eq!(text(Frame::Stack, Register::RDX), "lea rdx,[rsp+8]");
      assert_eq!(text(Frame::Stack, Register::R9), "lea r9,[rsp+8]");
   }
}
