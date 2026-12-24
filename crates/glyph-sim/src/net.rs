//! Deterministic in-memory virtual sockets (`SimNet`) and virtual-clock readiness poller
//! (`SimPoll`) with directional/symmetric partitions, latency/jitter delivery queues, and
//! tape-driven short-I/O / `EAGAIN` / `ECONNRESET` / drop fault injection.
//!
//! Adapted from `anomalyco/blood` (`std/sim/net.blood`, MIT).

// Populated by Wave 2B SimNet slice.
