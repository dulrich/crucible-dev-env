// Spike: does systemd's fd store hand a SIGKILLed service its socket, pipe and pidfd back?
use std::io::Write;
use std::os::unix::io::RawFd;

fn log(msg: &str) {
    let path = std::env::var("FDSPIKE_LOG").unwrap();
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(f, "[pid {}] {msg}", std::process::id()).unwrap();
}

fn notify_fd(fd: RawFd, name: &str) -> bool {
    let sock_path = std::env::var("NOTIFY_SOCKET").expect("NOTIFY_SOCKET");
    unsafe {
        let s = libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as u16;
        let bytes = sock_path.as_bytes();
        let off = if bytes[0] == b'@' { 1 } else { 0 };
        for (i, b) in bytes[off..].iter().enumerate() {
            addr.sun_path[i + off] = *b as libc::c_char;
        }
        let alen = (std::mem::size_of::<libc::sa_family_t>() + bytes.len()) as u32;
        let msg = format!("FDSTORE=1\nFDNAME={name}\n");
        let mut iov = libc::iovec { iov_base: msg.as_ptr() as *mut _, iov_len: msg.len() };
        let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut mh: libc::msghdr = std::mem::zeroed();
        mh.msg_name = &mut addr as *mut _ as *mut _;
        mh.msg_namelen = alen;
        mh.msg_iov = &mut iov;
        mh.msg_iovlen = 1;
        mh.msg_control = cbuf.as_mut_ptr() as *mut _;
        mh.msg_controllen = space;
        let c = libc::CMSG_FIRSTHDR(&mh);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
        *(libc::CMSG_DATA(c) as *mut RawFd) = fd;
        let r = libc::sendmsg(s, &mh, 0);
        libc::close(s);
        r >= 0
    }
}

fn peer(sock: RawFd, pipe_w: RawFd) -> ! {
    // Echo every read on the socket and write one byte to the pipe per message.
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(sock, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n <= 0 {
            unsafe { libc::_exit(0) };
        }
        unsafe {
            libc::write(sock, buf.as_ptr() as *const _, n as usize);
            libc::write(pipe_w, b"x".as_ptr() as *const _, 1);
        }
    }
}

fn main() {
    let listen_pid: Option<u32> = std::env::var("LISTEN_PID").ok().and_then(|v| v.parse().ok());
    let n: i32 = std::env::var("LISTEN_FDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    if listen_pid == Some(std::process::id()) && n > 0 {
        let names = std::env::var("LISTEN_FDNAMES").unwrap_or_default();
        log(&format!("RESTORED LISTEN_FDS={n} LISTEN_FDNAMES={names}"));
        let names: Vec<&str> = names.split(':').collect();
        let fd_of = |want: &str| names.iter().position(|x| *x == want).map(|i| 3 + i as i32);
        if let Some(pfd) = fd_of("pidfd") {
            let r = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pfd, 0, std::ptr::null::<u8>(), 0) };
            log(&format!("pidfd: signal-0 -> {r} (0 = peer alive and same process)"));
        } else {
            log("pidfd: MISSING");
        }
        match (fd_of("sock"), fd_of("ready")) {
            (Some(s), Some(p)) => unsafe {
                libc::write(s, b"ping".as_ptr() as *const _, 4);
                let mut buf = [0u8; 8];
                let n1 = libc::read(s, buf.as_mut_ptr() as *mut _, 8);
                let echoed = String::from_utf8_lossy(&buf[..n1.max(0) as usize]).to_string();
                let n2 = libc::read(p, buf.as_mut_ptr() as *mut _, 1);
                log(&format!("sock: echoed {echoed:?}; ready pipe read {n2} byte(s)"));
            },
            _ => log("sock/ready: MISSING"),
        }
    } else {
        log(&format!("FRESH (LISTEN_FDS={n})"));
        let mut sv = [0; 2];
        let mut pp = [0; 2];
        unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr());
            libc::pipe(pp.as_mut_ptr());
        }
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::close(sv[0]);
                libc::close(pp[0]);
            }
            peer(sv[1], pp[1]);
        }
        unsafe {
            libc::close(sv[1]);
            libc::close(pp[1]);
        }
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child, 0) } as RawFd;
        log(&format!("peer pid {child}, pidfd {pidfd}"));
        for (fd, name) in [(sv[0], "sock"), (pp[0], "ready"), (pidfd, "pidfd")] {
            log(&format!("store {name}: sendmsg ok={}", notify_fd(fd, name)));
        }
    }
    loop {
        unsafe { libc::pause() };
    }
}
