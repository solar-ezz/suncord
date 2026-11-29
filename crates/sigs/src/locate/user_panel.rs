//! The user area's panel stack, where `phoenix.ui.addUserPanel` draws.
//!
//! `discord-desktop/src/ui/user_panel.rs` renders the stack that holds the
//! voice, activity and account panels above the channel list's foot, a div it
//! names `user-panels` (labelled "User status and settings"). The runtime marks
//! that render and catches the name through its `Div::id` detour, which puts
//! the plugin panels first among the stack's children. The stack's background
//! is a later child that would paint over them, so the runtime also takes the
//! render's last call, which wraps the finished stack into the element it
//! returns, and moves them to just before the account row there.
//!
//! Only Windows is read so far.

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Op,
      Reg,
      Step,
      Value,
   },
};

/// Why a build other than Windows reports nothing.
pub const WINDOWS_ONLY: &str = "Windows only";

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct UserPanel {
   /// The render, which takes five arguments and returns its element through
   /// the return slot.
   pub render: usize,
   /// The render's call that wraps the finished stack (a `Div` in `rdx`) into
   /// the returned element (the return slot in `rcx`).
   pub wrap:   usize,
}

/// The user panel render: the one function naming both the `user-panels` stack
/// and the `user-panel-avatar`, with one caller (the user panel view), so a
/// shared helper is never taken.
pub fn user_panels(ix: &Index<'_>) -> Found<UserPanel> {
   if !matches!(ix.isa, Isa::X86_64 { win64: true }) {
      return Err(WINDOWS_ONLY.to_owned());
   }
   let render = ix
      .literal(b"user-panels")
      .and(&ix.literal(b"user-panel-avatar"))
      .one("user panel render")?;
   let callers = render.callers();
   let count = callers.iter().count();
   if count != 1 {
      return Err(format!("user panel render {render:?} has {count} callers, not 1"));
   }
   let wrap = wrap_call(ix.isa, &render.steps())
      .map_err(|err| format!("user panel render {render:?}: {err}"))?;
   Ok(UserPanel {
      render: render.start,
      wrap,
   })
}

/// The frame pointer the render addresses its locals from.
const RBP: Reg = 5;
/// How many steps into the render the prologue saves the return slot.
const PROLOGUE: usize = 40;
/// A `call rel32`, the only call `hook_call` redirects.
const CALL_REL32: u8 = 5;

/// The one `call rel32` that takes the render's return slot (reloaded from
/// where the prologue saved it) in `rcx` and two of the render's locals, the
/// stack `Div` and the `Rc`, in `rdx` and `r8`, set up by the three steps just
/// before it.
fn wrap_call(isa: Isa, steps: &[Step]) -> Result<usize, String> {
   let (Some(slot_reg), Some(div_reg), Some(rc_reg)) =
      (isa.slot(), isa.slot_arg(0), isa.slot_arg(1))
   else {
      return Err("no argument registers".to_owned());
   };
   let saves = steps
      .iter()
      .take(PROLOGUE)
      .filter_map(|step| match step.op {
         Op::Store {
            value: Value::Reg(reg),
            base: RBP,
            offset,
            size: 8,
         } if reg == slot_reg => Some(offset),
         _ => None,
      })
      .collect::<Vec<_>>();
   let [slot] = saves[..] else {
      return Err(format!("{} saves of the return slot, not 1", saves.len()));
   };
   let local = |op: Op, want: Reg| matches!(op, Op::Offset { reg, base: RBP, .. } if reg == want);
   let sites = steps
      .windows(4)
      .filter(|four| {
         let call = four[3];
         let setup = [four[0].op, four[1].op, four[2].op];
         matches!(call.op, Op::Call(_))
            && call.len == CALL_REL32
            && setup.iter().any(|&op| {
               op == Op::Load {
                  reg:    slot_reg,
                  base:   RBP,
                  offset: slot,
                  size:   8,
               }
            })
            && setup.iter().any(|&op| local(op, div_reg))
            && setup.iter().any(|&op| local(op, rc_reg))
      })
      .map(|four| four[3].at)
      .collect::<Vec<_>>();
   match sites[..] {
      [site] => Ok(site),
      _ => Err(format!("{} wrap calls, not 1", sites.len())),
   }
}
