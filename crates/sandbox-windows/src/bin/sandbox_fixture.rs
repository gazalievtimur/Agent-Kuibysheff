//! Tiny fixture binary for AppContainer integration tests.

#[cfg(windows)]
fn winsock_loopback_connect(port: u16) -> Result<(), i32> {
    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAStartup(wVersionRequested: u16, lpWSAData: *mut [u8; 408]) -> i32;
        fn WSACleanup() -> i32;
        fn WSAGetLastError() -> i32;
        fn socket(af: i32, typ: i32, protocol: i32) -> usize;
        fn connect(s: usize, name: *const u8, namelen: i32) -> i32;
        fn ioctlsocket(s: usize, cmd: i32, arg: *mut u32) -> i32;
        fn select(
            nfds: i32,
            readfds: *mut FdSet,
            writefds: *mut FdSet,
            exceptfds: *mut FdSet,
            timeout: *const TimeVal,
        ) -> i32;
        fn getsockopt(
            s: usize,
            level: i32,
            optname: i32,
            optval: *mut i32,
            optlen: *mut i32,
        ) -> i32;
        fn closesocket(s: usize) -> i32;
    }

    const AF_INET: i32 = 2;
    const SOCK_STREAM: i32 = 1;
    const IPPROTO_TCP: i32 = 6;
    const INVALID_SOCKET: usize = usize::MAX;
    const FIONBIO: i32 = 0x8004_667E_u32 as i32;
    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_ERROR: i32 = 0x1007;
    const WSA_EWOULDBLOCK: i32 = 10035;
    const WSA_EINPROGRESS: i32 = 10036;
    const WSA_ETIMEDOUT: i32 = 10060;

    #[repr(C)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct TimeVal {
        tv_sec: i32,
        tv_usec: i32,
    }

    #[repr(C)]
    struct FdSet {
        fd_count: u32,
        fd_array: [usize; 64],
    }

    impl FdSet {
        fn zero() -> Self {
            Self {
                fd_count: 0,
                fd_array: [0; 64],
            }
        }

        fn set(&mut self, sock: usize) {
            self.fd_array[self.fd_count as usize] = sock;
            self.fd_count += 1;
        }
    }

    let mut wsa_data = [0_u8; 408];
    // SAFETY: winsock startup for a single connect probe.
    let started = unsafe { WSAStartup(0x0202, &mut wsa_data) };
    if started != 0 {
        return Err(started);
    }
    let cleanup = || {
        // SAFETY: paired with WSAStartup.
        let _ = unsafe { WSACleanup() };
    };

    // SAFETY: standard IPv4 TCP socket create.
    let sock = unsafe { socket(AF_INET, SOCK_STREAM, IPPROTO_TCP) };
    if sock == INVALID_SOCKET {
        let err = unsafe { WSAGetLastError() };
        cleanup();
        return Err(err);
    }

    let mut non_blocking = 1_u32;
    // SAFETY: switch socket to non-blocking before connect.
    if unsafe { ioctlsocket(sock, FIONBIO, &mut non_blocking) } != 0 {
        let err = unsafe { WSAGetLastError() };
        // SAFETY: socket was created successfully.
        let _ = unsafe { closesocket(sock) };
        cleanup();
        return Err(err);
    }

    let addr = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: port.to_be(),
        sin_addr: 0x0100_007f,
        sin_zero: [0; 8],
    };
    // SAFETY: `addr` is a valid AF_INET sockaddr for 127.0.0.1.
    let rc = unsafe {
        connect(
            sock,
            (&raw const addr).cast::<u8>(),
            std::mem::size_of::<SockAddrIn>() as i32,
        )
    };
    if rc != 0 {
        let err = unsafe { WSAGetLastError() };
        if err != WSA_EWOULDBLOCK && err != WSA_EINPROGRESS {
            // SAFETY: socket was created successfully.
            let _ = unsafe { closesocket(sock) };
            cleanup();
            return Err(err);
        }
    }

    let mut write_fds = FdSet::zero();
    write_fds.set(sock);
    let mut except_fds = FdSet::zero();
    except_fds.set(sock);
    let timeout = TimeVal {
        tv_sec: 2,
        tv_usec: 0,
    };
    // SAFETY: fd sets contain `sock`; timeout is valid for this wait.
    let ready = unsafe {
        select(
            0,
            std::ptr::null_mut(),
            &mut write_fds,
            &mut except_fds,
            &raw const timeout,
        )
    };
    if ready == -1 {
        let err = unsafe { WSAGetLastError() };
        // SAFETY: socket was created successfully.
        let _ = unsafe { closesocket(sock) };
        cleanup();
        return Err(err);
    }

    let mut so_error = 0_i32;
    let mut optlen = std::mem::size_of::<i32>() as i32;
    // SAFETY: query pending connect error after select readiness (or timeout).
    if unsafe { getsockopt(sock, SOL_SOCKET, SO_ERROR, &mut so_error, &mut optlen) } != 0 {
        let err = unsafe { WSAGetLastError() };
        // SAFETY: socket was created successfully.
        let _ = unsafe { closesocket(sock) };
        cleanup();
        return Err(err);
    }
    if ready == 0 && so_error == 0 {
        // SAFETY: socket was created successfully.
        let _ = unsafe { closesocket(sock) };
        cleanup();
        return Err(WSA_ETIMEDOUT);
    }
    // SAFETY: connected or failed socket may be closed after the probe.
    let _ = unsafe { closesocket(sock) };
    cleanup();
    if so_error == 0 {
        Ok(())
    } else {
        Err(so_error)
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("echo") => {
            let msg = args.next().unwrap_or_default();
            println!("{msg}");
        }
        Some("sleep-ms") => {
            let ms: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(30_000);
            std::thread::sleep(std::time::Duration::from_millis(ms));
            println!("slept");
        }
        Some("write") => {
            let path = args.next().expect("write path");
            let body = args.next().unwrap_or_else(|| "x".to_string());
            match std::fs::write(&path, body) {
                Ok(()) => println!("wrote"),
                Err(err) => {
                    eprintln!("write failed: {err}");
                    std::process::exit(2);
                }
            }
        }
        Some("read") => {
            let path = args.next().expect("read path");
            match std::fs::read_to_string(&path) {
                Ok(body) => print!("{body}"),
                Err(err) => {
                    eprintln!("read failed: {err}");
                    std::process::exit(2);
                }
            }
        }
        Some("emit-bytes") => {
            let n: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(100);
            let chunk = "A".repeat(n.min(1_048_576));
            print!("{chunk}");
        }
        Some("connect-loopback") => {
            let port: u16 = args.next().and_then(|s| s.parse().ok()).unwrap_or(9);
            #[cfg(windows)]
            {
                match winsock_loopback_connect(port) {
                    Ok(()) => {
                        println!("connected");
                        std::process::exit(0);
                    }
                    Err(code) => {
                        eprintln!("connect failed: winsock error {code}");
                        std::process::exit(2);
                    }
                }
            }
            #[cfg(not(windows))]
            {
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
                match std::net::TcpStream::connect_timeout(
                    &addr,
                    std::time::Duration::from_millis(400),
                ) {
                    Ok(_) => {
                        println!("connected");
                        std::process::exit(0);
                    }
                    Err(err) => {
                        if let Some(code) = err.raw_os_error() {
                            eprintln!("connect failed: {err} (os error {code})");
                        } else {
                            eprintln!("connect failed: {err}");
                        }
                        std::process::exit(2);
                    }
                }
            }
        }
        other => {
            eprintln!("unknown mode: {other:?}");
            std::process::exit(1);
        }
    }
}
