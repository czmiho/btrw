use std::io;
use std::os::fd::RawFd;

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
const PR_SET_KEEPCAPS: libc::c_int = 8;
const PR_SET_DUMPABLE: libc::c_int = 4;
const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;
const PR_CAP_AMBIENT: libc::c_int = 47;
const PR_CAP_AMBIENT_CLEAR_ALL: libc::c_ulong = 4;
const SECCOMP_MODE_FILTER: libc::c_ulong = 2;

/// Ensures `fd` is a pipe or TTY (refuses writing directly to regular files or block devices).
pub fn output_is_pipe_or_tty(fd: RawFd) -> bool {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } < 0 {
        return false;
    }
    let st = unsafe { st.assume_init() };
    let ft = st.st_mode & libc::S_IFMT;
    ft == libc::S_IFIFO || (ft == libc::S_IFCHR && unsafe { libc::isatty(fd) } != 0)
}

/// Disables core dumps for this worker process.
pub fn disable_core_dumps() -> Result<(), String> {
    let lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) } < 0 {
        return Err(format!("disable core dumps: {}", io::Error::last_os_error()));
    }
    Ok(())
}

/// Closes all inherited file descriptors >= 3 via `SYS_close_range`.
pub fn close_inherited_fds() -> Result<(), String> {
    let rc = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) };
    if rc < 0 {
        return Err(format!(
            "close inherited descriptors: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Drops root privileges to `nobody:nogroup` (65534:65534), clears supplementary groups,
/// zeroes all Linux capability sets, clears ambient capabilities, and disables dumpability.
pub fn drop_privileges() -> Result<(), String> {
    if unsafe { libc::prctl(PR_SET_KEEPCAPS, 0 as libc::c_ulong, 0, 0, 0) } < 0 {
        return Err(format!("disable keepcaps: {}", io::Error::last_os_error()));
    }
    if unsafe { libc::setgroups(0, std::ptr::null()) } < 0
        || unsafe { libc::setresgid(65534, 65534, 65534) } < 0
        || unsafe { libc::setresuid(65534, 65534, 65534) } < 0
    {
        return Err(format!(
            "drop root to nobody: {}",
            io::Error::last_os_error()
        ));
    }
    let mut header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut caps = [CapData::default(); 2];
    if unsafe { libc::syscall(libc::SYS_capset, &mut header as *mut _, caps.as_mut_ptr()) } < 0 {
        return Err(format!(
            "drop all capabilities: {}",
            io::Error::last_os_error()
        ));
    }
    if unsafe { libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) } < 0 {
        return Err(format!(
            "clear ambient capabilities: {}",
            io::Error::last_os_error()
        ));
    }
    if unsafe { libc::syscall(libc::SYS_capget, &mut header as *mut _, caps.as_mut_ptr()) } < 0 {
        return Err(format!(
            "verify capabilities: {}",
            io::Error::last_os_error()
        ));
    }
    if (caps[0].effective
        | caps[0].permitted
        | caps[0].inheritable
        | caps[1].effective
        | caps[1].permitted
        | caps[1].inheritable)
        != 0
    {
        return Err("capability drop verification failed".to_string());
    }
    if unsafe { libc::prctl(PR_SET_DUMPABLE, 0 as libc::c_ulong, 0, 0, 0) } < 0 {
        return Err(format!(
            "disable dumpability: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Installs a fail-closed seccomp BPF filter permitting ONLY:
/// - `pread64` on the exact already-opened read-only block device fds
/// - `write` on stdout/stderr (fd 1/2)
/// - anonymous private `mmap` and essential memory/process/sleep syscalls
/// All opens, ioctls, writable operations, sockets, fork/clone, exec are denied with `EPERM`.
#[cfg(target_arch = "x86_64")]
pub fn install_readonly_seccomp(allowed_dev_fds: &[RawFd]) -> Result<(), String> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_ALU: u16 = 0x04;
    const BPF_AND: u16 = 0x50;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;

    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
    const OFF_NR: u32 = 0;
    const OFF_ARCH: u32 = 4;
    const OFF_ARG0_LO: u32 = 16;
    const OFF_ARG0_HI: u32 = 20;
    const OFF_ARG3_LO: u32 = 40;
    const OFF_ARG3_HI: u32 = 44;

    let mut insns: Vec<SockFilter> = Vec::with_capacity(128);
    let stmt = |code: u16, k: u32| SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |code: u16, k: u32, jt: u8, jf: u8| SockFilter { code, jt, jf, k };

    // Verify x86_64 architecture.
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARCH));
    insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0));
    insns.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));

    // Load syscall number.
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));

    let simple_syscalls: &[i64] = &[
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_brk,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_mprotect,
        libc::SYS_madvise,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_sigaltstack,
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_getrandom,
        libc::SYS_getrusage,
        libc::SYS_futex,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_close,
    ];
    for &nr in simple_syscalls {
        insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr as u32, 0, 1));
        insns.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    }

    let deny = SECCOMP_RET_ERRNO | (libc::EPERM as u32);

    // Allow `write` ONLY to fd 1 (stdout) and fd 2 (stderr).
    let j_write = insns.len();
    insns.push(jump(
        BPF_JMP | BPF_JEQ | BPF_K,
        libc::SYS_write as u32,
        0,
        0,
    ));
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_HI));
    insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 1, 0));
    insns.push(stmt(BPF_RET | BPF_K, deny));
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
    insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 1, 0, 1));
    insns.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 2, 0, 1));
    insns.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    insns.push(stmt(BPF_RET | BPF_K, deny));
    insns[j_write].jf = (insns.len() - j_write - 1) as u8;

    // Allow `pread64` ONLY on the pinned read-only block device fds.
    let j_pread = insns.len();
    insns.push(jump(
        BPF_JMP | BPF_JEQ | BPF_K,
        libc::SYS_pread64 as u32,
        0,
        0,
    ));
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_HI));
    insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 1, 0));
    insns.push(stmt(BPF_RET | BPF_K, deny));
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
    for &fd in allowed_dev_fds {
        insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, fd as u32, 0, 1));
        insns.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    }
    insns.push(stmt(BPF_RET | BPF_K, deny));
    insns[j_pread].jf = (insns.len() - j_pread - 1) as u8;

    // Allow `mmap` ONLY for anonymous private mappings.
    let j_mmap = insns.len();
    insns.push(jump(
        BPF_JMP | BPF_JEQ | BPF_K,
        libc::SYS_mmap as u32,
        0,
        0,
    ));
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG3_HI));
    insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 1, 0));
    insns.push(stmt(BPF_RET | BPF_K, deny));
    insns.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG3_LO));
    let mask = (libc::MAP_TYPE | libc::MAP_ANONYMOUS) as u32;
    let want = (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as u32;
    insns.push(stmt(BPF_ALU | BPF_AND | BPF_K, mask));
    insns.push(jump(BPF_JMP | BPF_JEQ | BPF_K, want, 1, 0));
    insns.push(stmt(BPF_RET | BPF_K, deny));
    insns.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    insns[j_mmap].jf = (insns.len() - j_mmap - 1) as u8;

    // Default deny everything else.
    insns.push(stmt(BPF_RET | BPF_K, deny));

    let prog = SockFprog {
        len: insns.len() as u16,
        filter: insns.as_ptr(),
    };
    if unsafe { libc::prctl(PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) } < 0
        || unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                SECCOMP_MODE_FILTER,
                &prog as *const SockFprog,
                0,
                0,
            )
        } < 0
    {
        return Err(format!(
            "install read-only seccomp policy: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
pub fn install_readonly_seccomp(_allowed_dev_fds: &[RawFd]) -> Result<(), String> {
    Err("audited read-only seccomp policy supports x86_64 only".to_string())
}
