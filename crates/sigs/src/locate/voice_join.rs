//! Voice channel join entry points and their shared pre-join gate, for
//! `ui.on-voice-join`.
//!
//! Desktop Phoenix has two user-initiated `"join voice"` paths:
//! 1. Direct `join_voice_channel` functions called from the sidebar channel
//!    click handler (`arg4` is `channel_id: u64`, returns `()`, takes no owned
//!    heap values).
//! 2. Monomorphized `select_voice_channel` wrappers (`arg1` is
//!    `channel_id: u64`) that call a shared pre-join gate right before
//!    connecting; returning `true` from that gate makes the wrapper drop its
//!    owned callback cleanly and return `false`.

use std::collections::{
   BTreeSet,
   HashSet,
};

use crate::{
   Found,
   index::{
      Func,
      Index,
   },
   locate::stack_arity,
   only,
};

/// Prefix of the `account_op_async<select_voice_channel<...>>` type name.
const SELECT_VOICE_OP: &[u8] =
   b"discord_desktop_voice::voice::op_runner::account_op_async<discord_desktop_voice::voice::joins::select_voice_channel";
/// Prefix of the `account_op_async<join_voice_channel<...>>` type name.
const JOIN_VOICE_OP: &[u8] =
   b"discord_desktop_voice::voice::op_runner::account_op_async<discord_desktop_voice::voice::joins::join_voice_channel";
/// Prefix of the `account_op_async<account_op_then<join_voice_channel<...>>>`
/// type name.
const JOIN_VOICE_THEN_OP: &[u8] =
   b"discord_desktop_voice::voice::op_runner::account_op_async<discord_desktop_voice::voice::op_runner::account_op_then<discord_desktop_voice::voice::joins::join_voice_channel";
/// The location string passed by user-initiated voice channel joins.
const JOIN_VOICE_LABEL: &[u8] = b"join voice";
/// Upper bound on the shared pre-join gate's size.
const MAX_GATE_SIZE: usize = 0x100;
/// Maximum argument count forwarded by `runtime-desktop`'s wrapper detour.
const MAX_WRAPPER_ARGS: usize = 8;
/// Maximum argument count forwarded by `runtime-desktop`'s direct join detour.
const MAX_JOIN_ARGS: usize = 6;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VoiceJoin {
   /// Shared pre-join gate called by every `select_voice_channel` wrapper.
   /// Returning `1` aborts the join cleanly after dropping the wrapper's
   /// callback.
   pub gate:     usize,
   /// `"join voice"` `select_voice_channel` wrappers whose second argument
   /// (`arg1`) is the target `channel_id: u64`.
   pub wrappers: Vec<usize>,
   /// Direct `"join voice"` `join_voice_channel` functions whose fifth argument
   /// (`arg4`) is the target `channel_id: u64`.
   pub joins:    Vec<usize>,
}

/// Locates the shared pre-join gate, every `"join voice"` wrapper calling it,
/// and the direct `"join voice"` functions called by sidebar voice clicks.
pub fn voice_join(ix: &Index<'_>) -> Found<VoiceJoin> {
   let ops = ix.literal(SELECT_VOICE_OP);
   if ops.is_empty() {
      return Err("select_voice_channel async op is never named in code".to_owned());
   }

   // Walk up `op -> builder -> runner -> wrapper` (3 hops) to collect the
   // `select_voice_channel` wrappers that call the shared pre-join gate.
   let mut select_wrappers = BTreeSet::new();
   for op in ops.iter() {
      for builder in op.callers().iter() {
         for runner in builder.callers().iter() {
            for wrapper in runner.callers().iter() {
               select_wrappers.insert(wrapper.start);
            }
         }
      }
   }
   let select_wrappers = select_wrappers.into_iter().collect::<Vec<_>>();
   if select_wrappers.len() < 2 {
      return Err(format!(
         "expected multiple select_voice_channel wrappers, found {}",
         select_wrappers.len()
      ));
   }

   let gate = shared_gate(ix, &select_wrappers)?;
   let gate_func = ix.func(gate)?;
   if let Some(arity) = stack_arity(ix, &gate_func) {
      return Err(format!(
         "pre-join gate at {gate:#x} reads {arity} stack arguments, expected register-only"
      ));
   }

   let join_callers = ix
      .literal(JOIN_VOICE_LABEL)
      .iter()
      .map(|func| func.start)
      .collect::<HashSet<_>>();
   if join_callers.is_empty() {
      return Err("no function loads the \"join voice\" label".to_owned());
   }

   let mut wrappers = BTreeSet::new();
   for caller in gate_func.callers().iter() {
      if is_join_target(ix, caller, &join_callers, MAX_WRAPPER_ARGS, "voice join wrapper")? {
         wrappers.insert(caller.start);
      }
   }
   let wrappers = wrappers.into_iter().collect::<Vec<_>>();
   if wrappers.is_empty() {
      return Err("no \"join voice\" wrapper calls the pre-join gate".to_owned());
   }

   // Direct `join_voice_channel` calls: `op -> builder -> join_fn`, called only
   // by a function loading `"join voice"`.
   let mut joins = BTreeSet::new();
   for op in ix
      .literal(JOIN_VOICE_OP)
      .iter()
      .chain(ix.literal(JOIN_VOICE_THEN_OP).iter())
   {
      for builder in op.callers().iter() {
         for join_fn in builder.callers().iter() {
            if is_join_target(ix, join_fn, &join_callers, MAX_JOIN_ARGS, "direct voice join")? {
               joins.insert(join_fn.start);
            }
         }
      }
   }
   let joins = joins.into_iter().collect::<Vec<_>>();
   if joins.is_empty() {
      return Err("no direct \"join voice\" function found".to_owned());
   }

   Ok(VoiceJoin {
      gate,
      wrappers,
      joins,
   })
}

/// Checks whether `func` is called by a `"join voice"` parent, rejecting any
/// candidate that is shared with other callers or exceeds `max_args`.
fn is_join_target(
   ix: &Index<'_>,
   func: &Func<'_>,
   join_callers: &HashSet<usize>,
   max_args: usize,
   kind: &str,
) -> Found<bool> {
   let parents = func.callers();
   if !parents
      .iter()
      .any(|parent| join_callers.contains(&parent.start))
   {
      return Ok(false);
   }
   if parents.len() != 1 {
      return Err(format!(
         "{kind} at {:#x} has {} callers, refusing shared target",
         func.start,
         parents.len()
      ));
   }
   if let Some(arity) = stack_arity(ix, func)
      && arity > max_args
   {
      return Err(format!(
         "{kind} at {:#x} takes {arity} arguments, expected at most {max_args}",
         func.start
      ));
   }
   Ok(true)
}

/// Finds the unique small callee common to every wrapper in `wrappers`, which
/// is the pre-join gate checked right before invoking `select_voice_channel`.
fn shared_gate(ix: &Index<'_>, wrappers: &[usize]) -> Found<usize> {
   let mut per_wrapper: Vec<BTreeSet<usize>> = Vec::with_capacity(wrappers.len());
   for &addr in wrappers {
      let func = ix.func(addr)?;
      let callees = func
         .calls_at()
         .into_iter()
         .map(|(_, callee)| callee)
         .collect::<BTreeSet<usize>>();
      per_wrapper.push(callees);
   }

   let max_callers = wrappers.len() * 2 + 4;
   let shared = per_wrapper[0]
      .iter()
      .copied()
      .filter(|callee| {
         per_wrapper[1..]
            .iter()
            .all(|other| other.contains(callee))
            && ix.func(*callee).is_ok_and(|func| {
               func.size() <= MAX_GATE_SIZE
                  && func.calls_at().len() == 1
                  && func.callers().len() <= max_callers
            })
      })
      .collect::<Vec<usize>>();
   only(shared, "shared pre-join gate across select_voice_channel wrappers")
}
