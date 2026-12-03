mod common;
use common::TestApp;
use hbbs::{api::CookiePolicy,oauth::OAuthRuntime};
use hbb_common::{futures_util::SinkExt,protobuf::Message,rendezvous_proto::{RendezvousMessage,RegisterPk,RequestRelay,rendezvous_message},AddrMangle};
use std::{net::{SocketAddr,TcpListener},path::Path,process::{Child,Command,Stdio},time::Duration};
use tungstenite::client::IntoClientRequest;

async fn hbbs_source(server: &common::rendezvous::MockHbbs, headers: &[(&str,&str)]) -> (SocketAddr,SocketAddr) {
    let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let mut message = RendezvousMessage::new();
    message.set_register_pk(RegisterPk { id:id.clone(),uuid:id.as_bytes().to_vec().into(),pk:vec![3;32].into(),..Default::default() });
    peer.send_to(&message.write_to_bytes().unwrap(),("127.0.0.1",server.port)).await.unwrap();
    let mut buffer = vec![0;65536];
    let (size,_) = tokio::time::timeout(Duration::from_secs(3),peer.recv_from(&mut buffer)).await.unwrap().unwrap();
    assert!(matches!(RendezvousMessage::parse_from_bytes(&buffer[..size]).unwrap().union,Some(rendezvous_message::Union::RegisterPkResponse(value)) if value.result.enum_value()==Ok(hbb_common::rendezvous_proto::register_pk_response::Result::OK)));
    let mut request = format!("ws://127.0.0.1:{}/",server.port+2).into_client_request().unwrap();
    for (key,value) in headers { request.headers_mut().append((*key).parse::<http::header::HeaderName>().unwrap(),value.parse().unwrap()); }
    let stream = tokio::net::TcpStream::connect(("127.0.0.1",server.port+2)).await.unwrap();
    let source = stream.local_addr().unwrap();
    let (mut socket,_) = tokio_tungstenite::client_async(request,stream).await.unwrap();
    message.set_request_relay(RequestRelay { id,uuid:uuid::Uuid::new_v4().to_string(),..Default::default() });
    socket.send(tungstenite::Message::Binary(message.write_to_bytes().unwrap().into())).await.unwrap();
    let (size,_) = tokio::time::timeout(Duration::from_secs(3),peer.recv_from(&mut buffer)).await.unwrap().unwrap();
    let forwarded = RendezvousMessage::parse_from_bytes(&buffer[..size]).unwrap();
    match forwarded.union { Some(rendezvous_message::Union::RequestRelay(value)) => (AddrMangle::decode(&value.socket_addr),source),other => panic!("unexpected forwarded relay request: {other:?}") }
}

struct MockHbbr { child: Child, port: u16, log: std::path::PathBuf }
impl MockHbbr {
    async fn start(directory: &Path, proxy: Option<&str>) -> Self {
        let port = loop {
            let main = TcpListener::bind("127.0.0.1:0").unwrap(); let port = main.local_addr().unwrap().port();
            if port<1024 || port>65530 { continue; }
            if let Ok(web) = TcpListener::bind(("127.0.0.1",port+2)) { drop(web); drop(main); break port; }
        };
        let log = directory.join("relay.log");
        let output = std::fs::File::create(&log).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_hbbr"));
        command.args(["--bind","127.0.0.1","--port",&port.to_string(),"--key",""])
            .current_dir(directory).env_clear().env("HOME",directory.join("home"))
            .env("XDG_CONFIG_HOME",directory.join("client-config"))
            .stdout(Stdio::from(output.try_clone().unwrap())).stderr(Stdio::from(output));
        if let Some(proxy) = proxy { command.env("WS_TRUSTED_PROXIES",proxy); }
        let mut server = Self { child:command.spawn().unwrap(),port,log };
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1",port)).is_ok() { return server; }
            assert!(server.child.try_wait().unwrap().is_none(),"hbbr exited before readiness");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("hbbr readiness timed out");
    }
    async fn source(&self, headers: &[(&str,&str)]) -> (SocketAddr,SocketAddr) {
        let mut request = format!("ws://127.0.0.1:{}/",self.port+2).into_client_request().unwrap();
        for (key,value) in headers { request.headers_mut().append((*key).parse::<http::header::HeaderName>().unwrap(),value.parse().unwrap()); }
        let stream = tokio::net::TcpStream::connect(("127.0.0.1",self.port+2)).await.unwrap();
        let source = stream.local_addr().unwrap();
        let (mut socket,_) = tokio_tungstenite::client_async(request,stream).await.unwrap();
        let uuid = uuid::Uuid::new_v4().to_string();
        let mut message = RendezvousMessage::new(); message.set_request_relay(RequestRelay { uuid:uuid.clone(),..Default::default() });
        socket.send(tungstenite::Message::Binary(message.write_to_bytes().unwrap().into())).await.unwrap();
        let marker = format!("New relay request {uuid} from ");
        for _ in 0..100 {
            let text = std::fs::read_to_string(&self.log).unwrap();
            if let Some(line) = text.lines().find(|line|line.contains(&marker)) {
                return (line.split_once(&marker).unwrap().1.parse().unwrap(),source);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("relay request log timed out");
    }
}
impl Drop for MockHbbr { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

#[tokio::test]
async fn direct_hbbs_websocket_cannot_replace_real_source_using_forwarded_headers() {
    let app = TestApp::new(CookiePolicy::default(),OAuthRuntime::new(Vec::new())).await;
    let path = app.database_path(); let server = common::rendezvous::MockHbbs::start(path.parent().unwrap(),&path).await;
    for headers in [vec![("x-real-ip","203.0.113.99")],vec![("x-forwarded-for","2001:db8::99")]] {
        let (observed,source) = hbbs_source(&server,&headers).await;
        assert_eq!(observed,source,"direct connection must retain its real source address");
    }
}

#[tokio::test]
async fn direct_hbbr_websocket_logs_real_peer_instead_of_spoofed_forwarded_ip() {
    let app = TestApp::new(CookiePolicy::default(),OAuthRuntime::new(Vec::new())).await;
    let path = app.database_path(); let server = MockHbbr::start(path.parent().unwrap(),None).await;
    for headers in [vec![("x-real-ip","203.0.113.99")],vec![("x-forwarded-for","2001:db8::99")]] {
        let (observed,source) = server.source(&headers).await;
        assert_eq!(observed,source,"untrusted headers must retain the real source address");
    }
}

#[tokio::test]
async fn trusted_hbbs_proxy_accepts_one_valid_ip_and_rejects_ambiguous_headers() {
    let app = TestApp::new(CookiePolicy::default(),OAuthRuntime::new(Vec::new())).await;
    let path = app.database_path();
    for config in ["127.0.0.1","127.0.0.2"] {
        let server = common::rendezvous::MockHbbs::start_with_proxy(path.parent().unwrap(),&path,Some(config)).await;
        for headers in [vec![("x-real-ip","203.0.113.9")],vec![("x-forwarded-for","2001:db8::9")],vec![("x-real-ip","203.0.113.9"),("x-forwarded-for","203.0.113.9")]] {
            let (observed,source) = hbbs_source(&server,&headers).await;
            let expected = if config=="127.0.0.1" { SocketAddr::new(headers[0].1.parse().unwrap(),source.port()) } else { source };
            assert_eq!(observed,expected);
        }
        for headers in [vec![],vec![("x-real-ip","invalid")],vec![("x-forwarded-for","203.0.113.9, 198.51.100.1")],vec![("x-real-ip","203.0.113.9"),("x-real-ip","203.0.113.9")],vec![("x-real-ip","203.0.113.9"),("x-forwarded-for","198.51.100.1")]] {
            let (observed,source) = hbbs_source(&server,&headers).await;
            assert_eq!(observed,source);
        }
    }
}

#[tokio::test]
async fn trusted_hbbr_proxy_logs_valid_ip_and_keeps_tcp_identity_for_bad_headers() {
    let app = TestApp::new(CookiePolicy::default(),OAuthRuntime::new(Vec::new())).await;
    let path = app.database_path();
    for config in ["127.0.0.1","127.0.0.2"] {
        let server = MockHbbr::start(path.parent().unwrap(),Some(config)).await;
        for headers in [vec![("x-real-ip","203.0.113.9")],vec![("x-forwarded-for","2001:db8::9")],vec![("x-real-ip","203.0.113.9"),("x-forwarded-for","203.0.113.9")]] {
            let (observed,source) = server.source(&headers).await;
            let expected = if config=="127.0.0.1" { SocketAddr::new(headers[0].1.parse().unwrap(),source.port()) } else { source };
            assert_eq!(observed,expected);
        }
        for headers in [vec![],vec![("x-real-ip","invalid")],vec![("x-forwarded-for","203.0.113.9, 198.51.100.1")],vec![("x-real-ip","203.0.113.9"),("x-real-ip","203.0.113.9")],vec![("x-real-ip","203.0.113.9"),("x-forwarded-for","198.51.100.1")]] {
            let (observed,source) = server.source(&headers).await;
            assert_eq!(observed,source);
        }
    }
}

#[test]
fn invalid_proxy_configuration_prevents_both_servers_from_starting() {
    let directory = std::env::temp_dir().join(format!("rustdesk-invalid-proxy-{}",uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    for binary in [env!("CARGO_BIN_EXE_hbbs"),env!("CARGO_BIN_EXE_hbbr")] {
        let output = Command::new(binary).args(["--bind","127.0.0.1","--key",""])
            .current_dir(&directory).env_clear().env("HOME",directory.join("home"))
            .env("XDG_CONFIG_HOME",directory.join("client-config"))
            .env("HTTP_PROXY","http://127.0.0.1:9").env("HTTPS_PROXY","http://127.0.0.1:9")
            .env("WS_TRUSTED_PROXIES","*").output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("WS_TRUSTED_PROXIES"));
    }
    assert!(!directory.join("id_ed25519").exists());
    std::fs::remove_dir_all(directory).unwrap();
}
