#![cfg(target_os = "linux")]
use cef_rs_core::ErrorCode;
use cef_rs_runtime::shm_pool::{checked_pool_layout, ShmPool};
use cef_rs_runtime::worker_ipc::{
    plan_child_fd_ops_multi, MultiFdOp, CMD_TARGET_FD, PROGRESS_TARGET_FD, SHM_TARGET_FD,
};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FdTarget {
    Stdin,
    Stdout,
    Stderr,
    ProgRead,
    ProgWrite,
    CmdRead,
    CmdWrite,
    Shm,
    Other(i32),
}

fn simulate_ops(table: &mut HashMap<i32, (FdTarget, bool)>, ops: &[MultiFdOp], context: &str) {
    let mut temps = [-1i32; 8];
    for &op in ops {
        match op {
            MultiFdOp::StageToTemp { slot, from, min_fd } => {
                let (target, _) = *table
                    .get(&from)
                    .unwrap_or_else(|| panic!("EBADF on StageToTemp({from}) [{context}]"));
                let mut free = min_fd;
                while table.contains_key(&free) {
                    free += 1;
                }
                // F_DUPFD clears FD_CLOEXEC on the newly allocated descriptor.
                table.insert(free, (target, false));
                temps[slot] = free;
            }
            MultiFdOp::Dup2 { from, to } => {
                let (target, _) = *table
                    .get(&from)
                    .unwrap_or_else(|| panic!("EBADF on Dup2({from} -> {to}) [{context}]"));
                table.insert(to, (target, false));
            }
            MultiFdOp::Dup2FromTemp { slot, to } => {
                let from = temps[slot];
                let (target, _) = *table.get(&from).unwrap_or_else(|| {
                    panic!("EBADF on Dup2FromTemp(slot={slot}, fd={from} -> {to}) [{context}]")
                });
                table.insert(to, (target, false));
            }
            MultiFdOp::ClearCloexec(fd) => {
                let entry = table
                    .get_mut(&fd)
                    .unwrap_or_else(|| panic!("EBADF on ClearCloexec({fd}) [{context}]"));
                entry.1 = false;
            }
            MultiFdOp::CloseTemp(slot) => {
                let fd = temps[slot];
                assert!(
                    table.remove(&fd).is_some(),
                    "double CloseTemp(slot={slot}, fd={fd}) [{context}]"
                );
                temps[slot] = -1;
            }
            MultiFdOp::Close(fd) => {
                assert!(
                    table.remove(&fd).is_some(),
                    "double Close({fd}) [{context}]"
                );
            }
        }
    }
}

/// Formal exhaustive proof (Safeguard #4):
/// Verifies `plan_child_fd_ops_multi` across ALL distinct 5-tuples `(prog_r, prog_w, cmd_r, cmd_w, shm)`
/// over colliding low descriptors `{0, 1, 3, 4, 5, 6, 7, 8}` (5,000+ exhaustive permutations!), proving:
///   1. `STDOUT (fd 1)` ALWAYS points to `Stderr`.
///   2. `fd 3` == `ProgWrite`, `fd 4` == `CmdRead`, `fd 5` == `Shm`, ALL with `FD_CLOEXEC == false`.
///   3. Zero `ProgRead` or `CmdWrite` descriptors remain open.
///   4. Zero leaked duplicate `ProgWrite`, `CmdRead`, or `Shm` descriptors exist outside `{3, 4, 5}`.
///   5. Zero EBADF or double-close errors ever occur.
#[test]
fn proof_plan_child_fd_ops_multi_exhaustive_3fd_collisions() {
    let domain = [0i32, 1, 3, 4, 5, 6, 7, 8];
    let mut verified_states = 0usize;

    for &prog_r in &domain {
        for &prog_w in &domain {
            if prog_w == prog_r {
                continue;
            }
            for &cmd_r in &domain {
                if cmd_r == prog_r || cmd_r == prog_w {
                    continue;
                }
                for &cmd_w in &domain {
                    if cmd_w == prog_r || cmd_w == prog_w || cmd_w == cmd_r {
                        continue;
                    }
                    for &shm in &domain {
                        if shm == prog_r || shm == prog_w || shm == cmd_r || shm == cmd_w {
                            continue;
                        }

                        let mut table: HashMap<i32, (FdTarget, bool)> = HashMap::new();
                        table.insert(libc::STDIN_FILENO, (FdTarget::Stdin, false));
                        table.insert(libc::STDOUT_FILENO, (FdTarget::Stdout, false));
                        table.insert(libc::STDERR_FILENO, (FdTarget::Stderr, false));
                        for target in [PROGRESS_TARGET_FD, CMD_TARGET_FD, SHM_TARGET_FD, 6] {
                            table
                                .entry(target)
                                .or_insert((FdTarget::Other(target), true));
                        }
                        table.insert(prog_r, (FdTarget::ProgRead, true));
                        table.insert(prog_w, (FdTarget::ProgWrite, false));
                        table.insert(cmd_r, (FdTarget::CmdRead, false));
                        table.insert(cmd_w, (FdTarget::CmdWrite, true));
                        table.insert(shm, (FdTarget::Shm, true)); // MFD_CLOEXEC starts true!

                        let mappings = [
                            (prog_w, PROGRESS_TARGET_FD),
                            (cmd_r, CMD_TARGET_FD),
                            (shm, SHM_TARGET_FD),
                        ];
                        let close_fds = [prog_r, cmd_w];
                        let ops = plan_child_fd_ops_multi(&mappings, &close_fds);
                        let ctx =
                            format!("pr={prog_r}, pw={prog_w}, cr={cmd_r}, cw={cmd_w}, shm={shm}");
                        simulate_ops(&mut table, &ops, &ctx);

                        assert_eq!(
                            table.get(&libc::STDOUT_FILENO),
                            Some(&(FdTarget::Stderr, false)),
                            "{ctx}"
                        );
                        assert_eq!(
                            table.get(&libc::STDERR_FILENO),
                            Some(&(FdTarget::Stderr, false)),
                            "{ctx}"
                        );
                        assert_eq!(
                            table.get(&PROGRESS_TARGET_FD),
                            Some(&(FdTarget::ProgWrite, false)),
                            "{ctx}"
                        );
                        assert_eq!(
                            table.get(&CMD_TARGET_FD),
                            Some(&(FdTarget::CmdRead, false)),
                            "{ctx}"
                        );
                        assert_eq!(
                            table.get(&SHM_TARGET_FD),
                            Some(&(FdTarget::Shm, false)),
                            "{ctx}"
                        );

                        assert!(
                            !table.values().any(|(t, _)| *t == FdTarget::ProgRead),
                            "ProgRead leaked [{ctx}]"
                        );
                        assert!(
                            !table.values().any(|(t, _)| *t == FdTarget::CmdWrite),
                            "CmdWrite leaked [{ctx}]"
                        );

                        let count_of =
                            |kind: FdTarget| table.values().filter(|(t, _)| *t == kind).count();
                        assert_eq!(
                            count_of(FdTarget::ProgWrite),
                            1,
                            "ProgWrite dup leaked [{ctx}]"
                        );
                        assert_eq!(count_of(FdTarget::CmdRead), 1, "CmdRead dup leaked [{ctx}]");
                        assert_eq!(count_of(FdTarget::Shm), 1, "Shm dup leaked [{ctx}]");

                        verified_states += 1;
                    }
                }
            }
        }
    }

    assert!(
        verified_states > 6_000,
        "expected >6000 exhaustive 3-FD collision states, got {verified_states}"
    );
}

/// Exhaustive S-13 proof: verifies `plan_child_fd_ops_multi` across collisions where `fd 2`
/// (`STDERR_FILENO`) is reused as one of the IPC descriptors (for example when the parent closed
/// stderr before calling `pipe()`), proving stdout/stderr never alias an IPC pipe and every target
/// fd holds the exact descriptor with zero leaks.
#[test]
fn proof_plan_child_fd_ops_multi_handles_fd2_collisions() {
    let domain = [0i32, 1, 2, 3, 4, 5, 6];
    let mut verified_states = 0usize;

    for &prog_r in &domain {
        for &prog_w in &domain {
            if prog_w == prog_r {
                continue;
            }
            for &cmd_r in &domain {
                if cmd_r == prog_r || cmd_r == prog_w {
                    continue;
                }
                for &cmd_w in &domain {
                    if cmd_w == prog_r || cmd_w == prog_w || cmd_w == cmd_r {
                        continue;
                    }
                    for &shm in &domain {
                        if shm == prog_r || shm == prog_w || shm == cmd_r || shm == cmd_w {
                            continue;
                        }
                        if ![prog_r, prog_w, cmd_r, cmd_w, shm].contains(&libc::STDERR_FILENO) {
                            continue;
                        }

                        let mut table: HashMap<i32, (FdTarget, bool)> = HashMap::new();
                        table.insert(libc::STDIN_FILENO, (FdTarget::Stdin, false));
                        table.insert(libc::STDOUT_FILENO, (FdTarget::Stdout, false));
                        table.insert(libc::STDERR_FILENO, (FdTarget::Stderr, false));
                        for target in [PROGRESS_TARGET_FD, CMD_TARGET_FD, SHM_TARGET_FD, 6] {
                            table
                                .entry(target)
                                .or_insert((FdTarget::Other(target), true));
                        }
                        table.insert(prog_r, (FdTarget::ProgRead, true));
                        table.insert(prog_w, (FdTarget::ProgWrite, false));
                        table.insert(cmd_r, (FdTarget::CmdRead, false));
                        table.insert(cmd_w, (FdTarget::CmdWrite, true));
                        table.insert(shm, (FdTarget::Shm, true));

                        let mappings = [
                            (prog_w, PROGRESS_TARGET_FD),
                            (cmd_r, CMD_TARGET_FD),
                            (shm, SHM_TARGET_FD),
                        ];
                        let close_fds = [prog_r, cmd_w];
                        let ops = plan_child_fd_ops_multi(&mappings, &close_fds);
                        let ctx = format!(
                            "fd2 pr={prog_r}, pw={prog_w}, cr={cmd_r}, cw={cmd_w}, shm={shm}"
                        );
                        simulate_ops(&mut table, &ops, &ctx);

                        assert_eq!(
                            table.get(&PROGRESS_TARGET_FD),
                            Some(&(FdTarget::ProgWrite, false)),
                            "{ctx}"
                        );
                        assert_eq!(
                            table.get(&CMD_TARGET_FD),
                            Some(&(FdTarget::CmdRead, false)),
                            "{ctx}"
                        );
                        assert_eq!(
                            table.get(&SHM_TARGET_FD),
                            Some(&(FdTarget::Shm, false)),
                            "{ctx}"
                        );
                        assert!(
                            !matches!(
                                table.get(&libc::STDOUT_FILENO).map(|(t, _)| *t),
                                Some(
                                    FdTarget::ProgRead
                                        | FdTarget::ProgWrite
                                        | FdTarget::CmdRead
                                        | FdTarget::CmdWrite
                                        | FdTarget::Shm
                                )
                            ),
                            "stdout aliased IPC fd [{ctx}]: {:?}",
                            table.get(&libc::STDOUT_FILENO)
                        );
                        assert!(
                            !table.contains_key(&libc::STDERR_FILENO),
                            "reused fd 2 was not closed [{ctx}]"
                        );
                        assert!(
                            !table.values().any(|(t, _)| *t == FdTarget::ProgRead),
                            "ProgRead leaked [{ctx}]"
                        );
                        assert!(
                            !table.values().any(|(t, _)| *t == FdTarget::CmdWrite),
                            "CmdWrite leaked [{ctx}]"
                        );
                        let count_of =
                            |kind: FdTarget| table.values().filter(|(t, _)| *t == kind).count();
                        assert_eq!(count_of(FdTarget::ProgWrite), 1, "{ctx}");
                        assert_eq!(count_of(FdTarget::CmdRead), 1, "{ctx}");
                        assert_eq!(count_of(FdTarget::Shm), 1, "{ctx}");
                        verified_states += 1;
                    }
                }
            }
        }
    }

    assert!(
        verified_states > 1_500,
        "expected >1500 exhaustive fd 2 collision states, got {verified_states}"
    );
}

/// Proof: `ShmPool` checked multiplication overflow guard + memfd read/write visibility & slot lifecycle.
#[test]
fn prop_shm_pool_checked_overflow_and_slot_visibility() {
    // Overflow & zero guards.
    assert_eq!(
        checked_pool_layout(0, 1920, 1080).unwrap_err().code,
        ErrorCode::InvalidArguments
    );
    assert_eq!(
        checked_pool_layout(4, 0, 1080).unwrap_err().code,
        ErrorCode::InvalidArguments
    );
    assert_eq!(
        checked_pool_layout(usize::MAX, 1920, 1080)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArguments
    );
    assert_eq!(
        checked_pool_layout(2, u32::MAX, u32::MAX).unwrap_err().code,
        ErrorCode::InvalidArguments
    );

    // Live Linux memfd allocation, acquire/release cycle, and shared read/write visibility.
    #[cfg(target_os = "linux")]
    {
        let mut pool = ShmPool::new(4, 16, 8).unwrap();
        assert_eq!(pool.slot_count(), 4);
        assert_eq!(pool.slot_bytes(), 16 * 8 * 4);
        assert!(pool.raw_fd() >= 0);

        let mut acquired = Vec::new();
        for _ in 0..4 {
            acquired.push(pool.acquire().unwrap());
        }
        assert_eq!(pool.acquire(), None);

        let region = pool.region();
        for (idx, &slot_id) in acquired.iter().enumerate() {
            let payload = vec![(idx as u8).wrapping_mul(37).wrapping_add(11); pool.slot_bytes()];
            region.write_slot(slot_id, &payload);
            assert_eq!(pool.slot_slice(slot_id), payload.as_slice());
        }

        // Double release must not duplicate slot_id in free_slots.
        pool.release(acquired[0]);
        pool.release(acquired[0]);
        assert_eq!(pool.free_count(), 1);
        assert_eq!(pool.acquire(), Some(acquired[0]));
        assert_eq!(pool.acquire(), None);
    }
}
