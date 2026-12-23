//! Moving more than one `put` carries: bytes, such as a large tar, put one part after another,
//! each part the file `part-NNNN` in a tar of its own, in the folder the caller names, which a
//! command in the environment then joins in order (`cat <folder>/part-* | …`). The contract's
//! `put` carries at most 64 MiB ("The 64 MiB limit" in `docs/contract.md`), and says to split
//! a larger transfer across several calls.

use std::time::Duration;

use crate::client::Provider;
use crate::error::{Error, ErrorKind};
use crate::types::EnvironmentId;

/// The most one part carries: the contract's 64 MiB for one put's tar, less room for the tar that
/// wraps each part (its header, padding, and end).
pub const PUT_PART: usize = 64 * 1024 * 1024 - 64 * 1024;

/// The name of part `n`, `part-NNNN`, which sorts in order.
pub fn part_name(n: usize) -> String {
    format!("part-{n:04}")
}

/// The tar of part `n` of some bytes, `part`, as the file [`part_name`]`(n)`.
pub fn part_tar(n: usize, part: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut header = tar::Header::new_gnu();
    header.set_size(part.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_data(&mut header, part_name(n), part)?;
    tar.into_inner()
}

/// Puts `bytes` in environment `id` at folder `at`, in parts of `part` bytes (at most
/// [`PUT_PART`]), one put after another, each part's put waiting at most what `wait` gives as
/// it starts and stopping once `cancelled` returns true, as [`Provider::put_within`] does.
/// Puts nothing for no bytes. A part that can't be packed is a `provider` error; the first put
/// that fails ends it with that put's error.
pub fn put_parts(
    provider: &Provider,
    id: &EnvironmentId,
    at: &str,
    bytes: &[u8],
    part: usize,
    wait: &dyn Fn() -> Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), Error> {
    for (n, chunk) in bytes.chunks(part.clamp(1, PUT_PART)).enumerate() {
        let tar = part_tar(n, chunk).map_err(|e| Error {
            kind: ErrorKind::Provider,
            message: format!("can't pack part {n} of a put: {e}"),
            retry_after_seconds: None,
        })?;
        provider.put_within(id, at, &tar, wait(), cancelled)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_part_and_its_tar_fit_one_puts_64_mib() {
        let tar = part_tar(0, &vec![0; PUT_PART]).unwrap();
        assert!(tar.len() <= 64 * 1024 * 1024, "{}", tar.len());
    }
}
