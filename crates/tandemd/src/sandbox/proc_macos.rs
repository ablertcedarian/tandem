//! macOS process facts for the spawn registry (SPEC §10.6): parent, start time and session of
//! a pid, from `proc_pidinfo(PROC_PIDTBSDINFO)` and `getsid`. std + libc only, so
//! `tests/macos_sandbox_check.sh` compile-checks it for aarch64-apple-darwin from Linux.
#![allow(unsafe_code)] // proc_pidinfo / getsid, each with a SAFETY note

/// `(ppid, start time in microseconds, session id)` of `pid`, or `None` when it is gone.
pub fn proc_info(pid: i32) -> Option<(i32, u64, i32)> {
    // SAFETY: zeroed proc_bsdinfo is a valid out-parameter of the size passed.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is a valid buffer of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: getsid takes a pid and has no memory effects.
    let sid = unsafe { libc::getsid(pid) };
    Some((
        info.pbi_ppid as i32,
        info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        sid,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn this_process_has_a_parent_and_a_start_time() {
        let (ppid, start, sid) = super::proc_info(std::process::id() as i32).unwrap();
        assert!(ppid > 0 && start > 0 && sid > 0);
    }
}
