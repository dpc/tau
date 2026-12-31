//! One restricted code mode VM per dedicated worker process. Never run
//! these loops in the supervising harness. Worker executables must install
//! [`WorkerAllocator`] as their global allocator from process startup.

mod host_bridge;
mod print_capture;
mod python;
mod scheme;
mod shared;
mod shell_output;
mod watchdog;
mod wire;

pub use monty_alloc::LimitedAllocator as WorkerAllocator;
pub use python::run_python;
pub use scheme::run_scheme;

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: WorkerAllocator = WorkerAllocator;

#[cfg(test)]
mod tests;
