//! `stagectl live …`: guest modules of a Stage that runs as a Relax live session.
//!
//! `load` and `stream` carry source text, so they are run here rather than turned into one
//! command up front: `stream` sends the whole text so far each time more of it arrives on
//! stdin, and once more, marked done, at the end.
//!
//! `patch` and `revert` change Stage's own source. Stage answers at once whether the text
//! landed; when it did not, the compiler's reasons come about a second later as an event, so
//! these two verbs subscribe to Stage's events before they send and wait for that verdict.
//! A patch succeeds when Stage runs the new text and, with `--keep`, the file holds it too;
//! a kept text that needs a fresh process succeeds as well, since Stage restarts into it.
//!
//! A reply has two levels. The transport's `ok` says Stage handled the command. The verdict's
//! own `ok`, inside `result`, says whether the guest's code was taken: a refused load is a
//! handled command whose verdict carries the compiler's text. The exit code follows the verdict.

mod format;
mod parse;
mod transport;
mod verdict;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use parse::EvalInput;
pub(crate) use parse::{parse_with_literal, LiveAction};
pub(crate) use transport::run;
