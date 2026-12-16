//! Three independent providers and state roots, connected only by the paths
//! returned from real shell commands. Hold each next sampling open as a
//! barrier.
use std::path::{Path, PathBuf};
use std::process::Child;

use tau_client::blob_socket::{ENV, Stream};
use tau_client::{BlobDownload, BlobUpload};
use tau_proto::{BlobDescriptor, BlobError, BlobIdentity, BlobOp, BlobSize, BlobValue};

use super::*;

struct Node {
    /// Isolated config, state, runtime and working directory.
    home: tempfile::TempDir,
    /// The projection published by this node's own shell.
    path: PathBuf,
    /// Running Tau exec.
    child: Child,
    /// Scripted provider continuation.
    ws: Ws,
    /// Session request key.
    key: String,
}

impl Node {
    fn start(upstream: Option<&Path>) -> Self {
        let home = bounded_runtime_tempdir();
        let dir = home.path();
        let socket = dir.join("scripted.sock");
        let listener = UnixListener::bind(&socket).expect("upstream");
        listener.set_nonblocking(true).expect("poll");
        let providers = dir.join("providers/provider-builtin");
        fs::create_dir_all(&providers).expect("profiles");
        fs::write(providers.join("private.json"),json!({"kind":"forwarded_chatgpt","credential":{"kind":"none"},"base_url":"http://localhost/scopes/fixed/v1","unix_socket":socket,"models":["gpt-5.6-sol"]}).to_string()).expect("profile");
        let config = json!({
            "agents":{"model":"private/gpt-5.6-sol"},
            "use_forwarded_blobs":upstream.is_some(),
            "extensions":{"core-shell":{"config":{"forward_blobs":true,"shell":{"command":"/bin/sh","extra_env":{(ENV):"stale"}}}}}
        });
        fs::write(dir.join("harness.yaml"), config.to_string()).expect("config");
        let child = isolated_tau_command(env!("CARGO_BIN_EXE_tau"), dir)
            .env("PATH", std::env::var_os("PATH").expect("path"))
            .env("TMPDIR", dir)
            .env(ENV, upstream.unwrap_or(Path::new("/stale")))
            .arg("--harness-config-dir")
            .arg(dir)
            .arg("--harness-state-dir")
            .arg(dir.join("state"))
            .args(["exec", "--ephemeral", "--timeout", "60s", "project blobs"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("Tau");
        let (mut ws, key) = accept(&listener);
        create(&mut ws, &key);
        let mut node = Self {
            home,
            path: PathBuf::new(),
            child,
            ws,
            key,
        };
        let output = node.tool(
            "exec_command",
            json!({"cmd":r#"printf %s "$TAU_FORWARDED_BLOB_SOCKET" > socket-path; printf ready"#}),
        );
        assert!(output.contains("ready"), "{output}");
        node.path = fs::read_to_string(node.home.path().join("work/socket-path"))
            .expect("path")
            .into();
        assert!(node.path.is_absolute());
        assert_ne!(upstream, Some(node.path.as_path()));
        node
    }

    fn tool(&mut self, name: &str, args: Value) -> String {
        event(
            &mut self.ws,
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","name":name,"call_id":format!("call_{name}"),"arguments":args.to_string()}}),
        );
        complete(&mut self.ws, &format!("resp_{name}"));
        create(&mut self.ws, &self.key)["input"].to_string()
    }

    fn stop(self) {
        finish(self.child, self.ws);
        assert!(!self.path.exists());
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.path).expect("projected listener")
    }

    fn get(&self, descriptor: &BlobDescriptor) -> Vec<u8> {
        let socket = self.connect();
        let mut download = BlobDownload::new(descriptor.key.clone());
        while let Some(op) = download.next_op() {
            download
                .accept(call(&socket, op).expect("get"))
                .expect("verify");
        }
        assert_eq!(download.descriptor(), Some(descriptor));
        download.into_bytes().expect("verified data")
    }

    fn put(&self, bytes: &[u8], name: &str) -> BlobDescriptor {
        let socket = self.connect();
        let mut upload =
            BlobUpload::with_metadata(bytes.to_vec(), Some(name.into()), Some("image/png".into()))
                .expect("metadata");
        while let Some(op) = upload.next_op() {
            upload
                .accept(call(&socket, op).expect("put"))
                .expect("verify");
        }
        upload.descriptor().expect("descriptor").clone()
    }
}

fn call(socket: &UnixStream, op: BlobOp) -> Result<BlobValue, BlobError> {
    Stream::new(socket).call(&op).expect("socket reply")
}

#[test]
fn recursive_blob_projection_uses_only_the_root_store() {
    let mut root = Node::start(None);
    let middle = Node::start(Some(&root.path));
    let mut leaf = Node::start(Some(&middle.path));
    let bytes = vec![0xab; tau_proto::BLOB_CHUNK_BYTES + 1];
    let uploaded = leaf.put(&bytes, "chunk.png");
    assert_eq!(root.get(&uploaded), bytes);
    assert_eq!(middle.get(&uploaded), bytes);
    let empty = root.put(&[], "empty.png");
    assert_eq!(leaf.get(&empty), Vec::<u8>::new());
    assert_ne!(empty, middle.put(&[], "different.png"));
    assert_eq!(
        call(
            &leaf.connect(),
            BlobOp::List {
                prefix: String::new(),
                limit: 1
            }
        ),
        Err(BlobError::Permission)
    );
    let missing: tau_proto::BlobKey = "abcdef0123456789abcdef01".parse().expect("key");
    for report_missing in [true, false] {
        assert_eq!(
            call(
                &leaf.connect(),
                BlobOp::Open {
                    key: missing.clone(),
                    report_missing
                }
            ),
            Err(if report_missing {
                BlobError::NotFound
            } else {
                BlobError::Unavailable
            })
        );
    }

    // A local peer knowing an ID cannot borrow another stream's authority.
    let first = leaf.connect();
    let BlobValue::Upload { upload } = call(
        &first,
        BlobOp::Begin {
            size: BlobSize::new(0).expect("size"),
            identity: BlobIdentity::metadata(None, None).expect("identity"),
        },
    )
    .expect("begin") else {
        panic!("expected handle")
    };
    let finalize = BlobOp::Finalize { upload };
    assert_eq!(
        call(&leaf.connect(), finalize.clone()),
        Err(BlobError::Permission)
    );
    drop(first);
    assert_eq!(call(&leaf.connect(), finalize), Err(BlobError::Permission));
    assert_eq!(leaf.put(&bytes, "chunk.png"), uploaded);

    // A native shell import shares the same reply loop with the relay.
    let dir = leaf.home.path().join("work/bundle");
    fs::create_dir(&dir).expect("bundle");
    fs::write(dir.join("actual.png"), &bytes).expect("source");
    let packed = tau_blob::pack(&dir, Default::default(), || false).expect("pack");
    let result = leaf.tool("export", json!({"path":"bundle"}));
    let expected = BlobDescriptor::from_bytes(
        &packed,
        BlobIdentity::metadata(Some("bundle".into()), Some(tau_blob::DIRECTORY_MIME.into()))
            .expect("metadata"),
    )
    .expect("descriptor");
    assert!(result.contains(expected.key.as_str()), "{result}");
    assert_eq!(root.get(&expected), packed);
    let second = root.connect();
    let result = thread::scope(|scope| {
        let concurrent = scope.spawn(|| {
            let mut download = BlobDownload::new(uploaded.key.clone());
            while let Some(op) = download.next_op() {
                download
                    .accept(call(&second, op).expect("relay"))
                    .expect("verify");
            }
            assert_eq!(download.into_bytes().expect("data"), bytes);
        });
        let result = root.tool("import", json!({"key":expected.key.as_str()}));
        concurrent.join().expect("concurrent download");
        result
    });
    assert!(result.contains("directory"), "{result}");
    assert!(root.home.path().join("state/blobs/blake3").exists());
    for node in [&middle, &leaf] {
        assert!(!node.home.path().join("state/blobs/blake3").exists());
    }
    middle.stop();
    assert_eq!(
        call(&leaf.connect(), BlobOp::Available),
        Err(BlobError::Unavailable)
    );
    assert_eq!(root.get(&uploaded), bytes);
    leaf.stop();
    root.stop();
}
