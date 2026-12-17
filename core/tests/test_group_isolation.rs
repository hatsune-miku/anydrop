use anydrop::{
    network::peer::Peer,
    packet::{
        data::{magic_numbers::MagicNumbers, text_packet::TextPacket},
        protocol::serialize::Serialize,
    },
    service::{
        context::data_service_context::DataServiceContext,
        data_service::DataService,
        directory::{Directory, Entry, Route},
        discovery_service::DiscoveryService,
    },
    transfer::{
        self,
        scope::{send_text, Access},
        Decision, TransferStatus,
    },
};
use std::{
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

const HOST: &str = "127.0.0.1";
fn announce(view: &Directory, remote: &Directory, port: u16) -> Entry {
    let peer = Peer::new(&HOST.to_owned(), port, None).with_device_id(&remote.me.device);
    let entry = Entry::new(peer, remote.me.group, &remote.me.session, remote.visible);
    view.observe(entry.clone());
    entry
}

#[test]
fn changing_groups_revokes_all_interfaces_and_never_promotes_other_peers() {
    let a = Directory::new("a".into(), 7, 9819, true);
    let b = Directory::new("b".into(), 7, 9819, true);
    announce(&a, &b, 9819);
    a.observe(Entry::new(
        Peer::new(&"192.0.2.42".into(), 9819, None).with_device_id("b"),
        7,
        &b.me.session,
        true,
    ));
    let hosts = [HOST.into()];
    let (_, old) = a.target(&hosts, None).unwrap();
    assert_eq!(a.list(false).len(), 2);
    let moved = Directory::new("b".into(), 8, 9819, true);
    let other = announce(&a, &moved, 9819);
    assert!(a.list(false).is_empty());
    assert!(!a.outgoing(HOST, &old));
    assert!(a.target(&hosts, None).is_err());
    let (_, route) = a.target(&hosts, Some(&moved.me)).unwrap();
    assert!(DataService::send_scoped(
        &a,
        &route,
        &other.peer,
        MagicNumbers::Text,
        &vec![],
        Duration::ZERO
    )
    .is_err());
    announce(&a, &Directory::new("b".into(), 8, 9819, false), 9819);
    assert!(a.list(true).is_empty());
    let private = Directory::new("c".into(), 5, 9819, false);
    announce(&private, &b, 9819);
    assert!(private.list(true).is_empty());
    a.close();
    assert!(!a.outgoing(HOST, &route));
}

#[test]
fn clipboard_checks_both_sessions_before_the_body_and_rejects_legacy_writes() {
    let reservation = TcpListener::bind((HOST, 0)).unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let a = Directory::new("a".into(), 7, 9819, true);
    let b = Directory::new("b".into(), 7, port, true);
    let target = announce(&a, &b, port);
    announce(&b, &a, 9819);
    let discovery = Arc::new(DiscoveryService::new());
    discovery.use_directory(b.clone());
    let (tx, rx) = mpsc::channel();
    let context = DataServiceContext::new(
        HOST.into(),
        port,
        Arc::new(Box::new(move |p, _| tx.send(p.text().clone()).unwrap())),
        Arc::new(Box::new(|_, _| {})),
        discovery,
    );
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let worker = std::thread::spawn(move || {
        DataService::run(context, Box::new(move || done.load(Ordering::SeqCst))).unwrap()
    });
    for _ in 0..100 {
        if TcpStream::connect((HOST, port)).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let packet = TextPacket::new("test".into()).unwrap().serialize();
    let timeout = Duration::from_secs(2);
    let transmit = |route: &Route| {
        DataService::send_scoped(
            &a,
            route,
            &target.peer,
            MagicNumbers::Text,
            &packet,
            timeout,
        )
    };
    let route = Route {
        from: a.me.clone(),
        to: b.me.clone(),
    };
    transmit(&route).unwrap();
    assert_eq!(rx.recv_timeout(timeout).unwrap(), "test");
    let _ =
        DataService::send_once_with_retry(&target.peer, port, MagicNumbers::Text, &packet, timeout);
    let stale = Directory::new("b".into(), 7, port, true);
    announce(&a, &stale, port);
    assert!(transmit(&Route {
        from: a.me.clone(),
        to: stale.me.clone()
    })
    .is_err());
    announce(&a, &b, port);
    announce(&b, &Directory::new("a".into(), 8, 9819, true), 9819);
    assert!(transmit(&route).is_err());
    assert!(rx.recv_timeout(Duration::from_millis(180)).is_err());
    stop.store(true, Ordering::SeqCst);
    worker.join().unwrap();
}

#[test]
fn cross_group_quic_requires_a_fresh_decision_for_each_text_and_file() {
    let a = Directory::new("a".into(), 7, 9819, true);
    let b = Directory::new("b".into(), 8, 9819, true);
    let (offers, requests) = mpsc::channel();
    let (copies, received) = mpsc::channel();
    let (progress, events) = mpsc::channel();
    let allow = Arc::new(AtomicBool::new(false));
    let flag = allow.clone();
    let receiver = transfer::start_scoped_server(
        (std::net::Ipv4Addr::LOCALHOST, 0).into(),
        "b".into(),
        move |o| offers.send(o).unwrap(),
        |_| {},
        |_| {},
        Some(Access {
            directory: b.clone(),
            ask_text: Box::new(move |_, g, size, tx| {
                assert_eq!((g, size), (7, 6));
                let _ = tx.send(flag.swap(false, Ordering::SeqCst));
            }),
            copy_text: Box::new(move |s| copies.send(s).is_ok()),
        }),
    )
    .unwrap();
    let sender = transfer::start_scoped_server(
        (std::net::Ipv4Addr::LOCALHOST, 0).into(),
        "a".into(),
        |_| {},
        move |p| {
            if matches!(
                p.status,
                TransferStatus::AllDone | TransferStatus::Rejected | TransferStatus::Error
            ) {
                let _ = progress.send(p.status);
            }
        },
        |_| {},
        Some(Access {
            directory: a.clone(),
            ask_text: Box::new(|_, _, _, _| panic!()),
            copy_text: Box::new(|_| false),
        }),
    )
    .unwrap();
    let addr = receiver.local_addr();
    announce(&a, &b, addr.port());
    announce(&b, &a, sender.local_addr().port());
    let route = Route {
        from: a.me.clone(),
        to: b.me.clone(),
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let text = || rt.block_on(send_text(a.clone(), addr, route.clone(), "你好".into()));
    assert!(text().is_err());
    assert!(received.try_recv().is_err());
    allow.store(true, Ordering::SeqCst);
    text().unwrap();
    assert_eq!(received.try_recv().unwrap(), "你好");
    assert!(text().is_err());
    assert!(received.try_recv().is_err());

    let root = std::env::temp_dir().join(format!("anydrop-group-{}", rand::random::<u64>()));
    let save = root.join("saved");
    std::fs::create_dir_all(&save).unwrap();
    let path = root.join("sample.txt");
    std::fs::write(&path, "sample").unwrap();
    let timeout = Duration::from_secs(6);
    for accept in [false, true, false] {
        let id = sender
            .send_scoped(addr, vec![path.clone()], route.clone())
            .unwrap();
        let offer = requests.recv_timeout(timeout).unwrap();
        assert_eq!(offer.transfer_id, id);
        assert_eq!(offer.route.as_ref(), Some(&route));
        assert!(events.try_recv().is_err());
        // A non-interactive accept must not consume this request.
        receiver.respond(
            id,
            Decision::Accept {
                save_root: save.clone(),
            },
        );
        receiver.respond_manually(
            id,
            if accept {
                Decision::Accept {
                    save_root: save.clone(),
                }
            } else {
                Decision::Reject {
                    reason: "no".into(),
                }
            },
        );
        assert_eq!(
            events.recv_timeout(timeout).unwrap(),
            if accept {
                TransferStatus::AllDone
            } else {
                TransferStatus::Rejected
            }
        );
    }
    assert_eq!(std::fs::read_dir(&save).unwrap().count(), 1);
    assert_eq!(
        std::fs::read_to_string(save.join("sample.txt")).unwrap(),
        "sample"
    );
    std::fs::remove_dir_all(root).unwrap();
}
