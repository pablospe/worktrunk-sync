//! Library surface for the `wt-sync` binary and its parent-inference benches.
//! Not a stable API: the modules are public only so benches can reach them.

mod gh_stack;
#[doc(hidden)]
pub mod parent_infer;
mod remote_state;
#[doc(hidden)]
pub mod sync;
