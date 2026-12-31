//! SIWC sign-in, refresh and keep-alive against a mock authorization server.

use super::*;
use crate::cp_routes::codex_cred_runtime::GatewaySlotCredRuntime;
use crate::cp_routes::codex_cred_runtime::tests::{seed_codex_vm, siwc_runtime};
use crate::cp_routes::vm_codex::has_codex_credential;
use crate::cp_routes::vm_codex::write_codex_accounts;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use std::collections::VecDeque;
use std::sync::OnceLock;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use vm2_panel::handlers::slots::credw::port::SlotCredRuntime as _;

const CLIENT: &str = "app_issued_1";
const SUBJECT: &str = "user-subject-1";
const DAY_MS: i64 = 24 * 3600 * 1000;

/// The signing key of the mock, generated once per run (no private key in the repository).
fn signing_key() -> &'static ring::rsa::KeyPair {
    static KEY: OnceLock<ring::rsa::KeyPair> = OnceLock::new();
    KEY.get_or_init(|| {
        let out = std::process::Command::new("openssl")
            .args(["genpkey", "-algorithm", "RSA", "-outform", "DER"])
            .args(["-pkeyopt", "rsa_keygen_bits:2048"])
            .output()
            .expect("openssl genpkey");
        assert!(out.status.success(), "openssl genpkey failed");
        // OpenSSL 3.5 writes PKCS#1 here, other versions PKCS#8.
        ring::rsa::KeyPair::from_der(&out.stdout)
            .or_else(|_| ring::rsa::KeyPair::from_pkcs8(&out.stdout))
            .expect("RSA key")
    })
}

fn jwks() -> Value {
    let public = ring::rsa::PublicKeyComponents::<Vec<u8>>::from(signing_key().public());
    json!({ "keys": [{
        "kid": "k1", "kty": "RSA", "alg": "RS256", "use": "sig",
        "n": URL_SAFE_NO_PAD.encode(public.n),
        "e": URL_SAFE_NO_PAD.encode(public.e),
    }]})
}

fn sign(header: &Value, claims: &Value) -> String {
    let part = |v: &Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap());
    let signed = format!("{}.{}", part(header), part(claims));
    let key = signing_key();
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
}

fn id_token(claims: &Value) -> String {
    sign(&json!({ "alg": "RS256", "kid": "k1" }), claims)
}

fn now_sec() -> i64 {
    CpRoutesState::now_ms() / 1000
}

fn claims(nonce: Option<&str>) -> Value {
    let mut c = json!({
        "iss": ISSUER, "sub": SUBJECT, "aud": CLIENT, "email": "siwc@example.invalid",
        "exp": now_sec() + 3600, "iat": now_sec(),
    });
    if let Some(nonce) = nonce {
        c["nonce"] = json!(nonce);
    }
    c
}

/// A token answer whose tokens all contain `secret-`, so a leak is easy to search for.
fn answer(n: u32, id_token: Option<String>) -> Value {
    let mut a = json!({
        "token_type": "Bearer",
        "access_token": format!("secret-at-{n}"),
        "refresh_token": format!("secret-rt-{n}"),
        "expires_in": 3600,
        "scope": SCOPE,
    });
    if let Some(token) = id_token {
        a["id_token"] = json!(token);
    }
    a
}

#[derive(Default)]
struct Mock {
    /// `(path, form)` of every request.
    hits: Mutex<Vec<(&'static str, HashMap<String, String>)>>,
    jwks_down: std::sync::atomic::AtomicBool,
    answers: Mutex<VecDeque<(u16, String)>>,
}

impl Mock {
    fn push(&self, status: u16, body: &Value) {
        self.answers.lock().push_back((status, body.to_string()));
    }

    fn token_requests(&self) -> Vec<HashMap<String, String>> {
        let hits = self.hits.lock();
        hits.iter()
            .filter(|(path, _)| *path == "token")
            .map(|(_, form)| form.clone())
            .collect()
    }
}

struct Fixture {
    dir: PathBuf,
    rt: GatewaySlotCredRuntime,
    siwc: SiwcRuntime,
    mock: Arc<Mock>,
    server: tokio::task::JoinHandle<()>,
    address: std::net::SocketAddr,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn local_slot(vm_id: &str) -> Value {
    json!({
        "id": vm_id, "platform": "openai", "status": "running", "runtime": { "type": "host" },
        "proxy": { "id": "px-local", "host": "local", "port": 0 },
        "codex": { "installation_id": "iid" },
        "unschedulable": { "reason": "no_credential", "detail": null, "at": "2027-01-15T08:00:00.000Z" },
        "schedulable": false,
    })
}

async fn fixture() -> Fixture {
    let mock = Arc::new(Mock::default());
    let (on_jwks, on_token) = (Arc::clone(&mock), Arc::clone(&mock));
    let app = Router::new()
        .route(
            "/jwks",
            get(move || async move {
                on_jwks.hits.lock().push(("jwks", HashMap::new()));
                let status = if on_jwks.jwks_down.load(std::sync::atomic::Ordering::SeqCst) {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::OK
                };
                (status, jwks().to_string())
            }),
        )
        .route(
            "/token",
            post(move |body: String| async move {
                let form = url::form_urlencoded::parse(body.as_bytes())
                    .into_owned()
                    .collect();
                on_token.hits.lock().push(("token", form));
                // Long enough for a second refresh to arrive while this one is in flight.
                tokio::time::sleep(Duration::from_millis(30)).await;
                let next = on_token.answers.lock().pop_front();
                let (status, body) = next.unwrap_or((500, "unexpected request".into()));
                (StatusCode::from_u16(status).unwrap(), body)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (dir, rt) = siwc_runtime(
        format!("http://{address}/jwks"),
        format!("http://{address}/token"),
    )
    .await;
    seed_codex_vm(&rt, "vm-c-01", local_slot("vm-c-01"));
    let siwc = rt.siwc();
    Fixture {
        dir,
        rt,
        siwc,
        mock,
        server,
        address,
    }
}

fn query(url: &str) -> HashMap<String, String> {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

fn callback(state: &str, client_id: &str) -> String {
    format!("{REDIRECT_URI}?code=code-1&state={state}&client_id={client_id}")
}

impl Fixture {
    async fn generate(&self, vm_id: &str) -> Result<Value, CodexCredError> {
        let body = json!({ "flavor": "siwc" });
        self.rt.codex_generate_auth_url(vm_id, "", &body).await
    }

    async fn exchange(
        &self,
        vm_id: &str,
        session: &Value,
        code: &str,
    ) -> Result<Value, CodexCredError> {
        let session_id = session["session_id"].as_str().unwrap();
        self.rt
            .codex_exchange_auth_code(
                &json!({ "id": vm_id }),
                session_id,
                code,
                "",
                &json!({ "flavor": "siwc" }),
                "admin",
            )
            .await
    }

    /// Generate, answer with the (edited) ID token claims and token answer, exchange.
    async fn sign_in_with(
        &self,
        vm_id: &str,
        edit: impl FnOnce(&mut Value, &mut Value),
    ) -> Result<Value, CodexCredError> {
        let session = self.generate(vm_id).await?;
        let nonce = query(session["auth_url"].as_str().unwrap())["nonce"].clone();
        let (mut claims, mut answer) = (claims(Some(&nonce)), answer(1, None));
        edit(&mut claims, &mut answer);
        if answer.get("id_token").is_none() {
            answer["id_token"] = json!(id_token(&claims));
        }
        self.mock.answers.lock().clear();
        self.mock.push(200, &answer);
        let state = session["state"].as_str().unwrap();
        self.exchange(vm_id, &session, &callback(state, CLIENT))
            .await
    }

    async fn sign_in(&self, vm_id: &str) -> Value {
        self.sign_in_with(vm_id, |_, _| {}).await.expect("sign in")
    }

    async fn refresh(&self, vm_id: &str) -> Result<Value, CodexCredError> {
        let vm = json!({ "id": vm_id });
        self.rt.codex_refresh_credential(&vm).await
    }

    fn file(&self, vm_id: &str) -> PathBuf {
        self.siwc.slot_dir(vm_id).join(CREDENTIAL_FILE)
    }

    fn vm(&self, vm_id: &str) -> Value {
        to_serde(&JsValue::Object(self.siwc.read_vm(vm_id).unwrap()))
    }

    fn stored(&self, vm_id: &str) -> Credential {
        self.siwc.load(vm_id).unwrap().expect("credential file")
    }

    fn set_test_proxy(&self, vm_id: &str) {
        let mut vm = self.vm(vm_id);
        vm["proxy"] = json!({
            "id": "px-test",
            "url": format!("http://{}", self.address),
        });
        assert!(
            credential_proxy(&vm).unwrap().is_some(),
            "test binding must resolve to an outbound proxy"
        );
        let JsValue::Object(record) = from_serde(&vm) else {
            panic!("test VM must remain an object");
        };
        self.rt.vm_store.write_exit(vm_id, &record).unwrap();
        assert!(
            credential_proxy(&self.vm(vm_id)).unwrap().is_some(),
            "test binding must be persisted"
        );
    }

    fn clear_no_credential_marker(&self, vm_id: &str) {
        let patched = self
            .rt
            .vm_store
            .patch(vm_id, |record| {
                vm2_slot::schedule_state::apply_clear_unschedulable(
                    record,
                    "credential_import",
                    CpRoutesState::now_ms(),
                )
                .expect("credential import may clear the onboarding marker");
                vm2_slot::vm_file::Patch::Mutated
            })
            .expect("clear the onboarding marker");
        assert!(patched.is_some(), "the fixture VM must exist");
    }

    /// Rewrite the stored credential, e.g. to age it.
    fn edit_stored(&self, vm_id: &str, edit: impl FnOnce(&mut Credential)) {
        let mut cred = self.stored(vm_id);
        edit(&mut cred);
        std::fs::write(self.file(vm_id), serde_json::to_vec(&cred).unwrap()).unwrap();
    }

    fn assert_not_signed_in(&self, vm_id: &str, why: &str) {
        assert!(!self.file(vm_id).exists(), "{why}: file written");
        assert_eq!(
            self.vm(vm_id).pointer("/codex/siwc"),
            None,
            "{why}: metadata written"
        );
    }
}

fn code<T>(result: Result<T, CodexCredError>) -> (u16, String) {
    let error = result.err().expect("refused");
    (error.status, error.code)
}

#[tokio::test]
async fn authorization_parameters_of_a_first_sign_in_and_a_reauthorization() {
    let f = fixture().await;
    let first =
        f.rt.codex_generate_auth_url(
            "vm-c-01",
            "",
            &json!({ "flavor": "siwc", "agent_name": " 我的代理 " }),
        )
        .await
        .unwrap();
    let url = first["auth_url"].as_str().unwrap();
    assert!(url.starts_with("https://auth.openai.com/api/accounts/authorize?"));
    let q = query(url);
    let host = std::fs::read_to_string(f.dir.join("data").join(HOST_ID_FILE)).unwrap();
    for (key, expected) in [
        ("response_type", "code"),
        ("client_id", "dynamic_agent_client"),
        ("redirect_uri", "http://127.0.0.1:1455/auth/callback"),
        ("resource", "https://api.openai.com/v1"),
        (
            "scope",
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
        ),
        ("ext_agent_host_id", &format!("urn:uuid:{host}")),
        ("code_challenge_method", "S256"),
        ("agent_name_hint", "我的代理"),
        ("state", first["state"].as_str().unwrap()),
    ] {
        assert_eq!(q[key], expected, "{key}");
    }
    let session_id = first["session_id"].as_str().unwrap();
    let session = f.siwc.sessions.0.lock()[session_id].clone();
    assert_eq!(q["code_challenge"], sha256_b64url(&session.code_verifier));
    assert_eq!(q["nonce"], session.nonce);
    assert_eq!(q.len(), 11);
    // The verifier and the nonce stay on the server.
    assert!(!first.to_string().contains(&session.code_verifier));

    f.sign_in("vm-c-01").await;
    let again = f.generate("vm-c-01").await.unwrap();
    let q = query(again["auth_url"].as_str().unwrap());
    assert_eq!(q["client_id"], CLIENT);
    assert!(!q.contains_key("agent_name_hint"));
    assert_eq!(q["ext_agent_host_id"], format!("urn:uuid:{host}"));
    assert_ne!(q["state"], first["state"].as_str().unwrap());

    for name in ["a\nb".to_owned(), "x".repeat(513)] {
        let body = json!({ "flavor": "siwc", "agent_name": name });
        let refused = f.rt.codex_generate_auth_url("vm-c-01", "", &body).await;
        assert_eq!(code(refused).1, "agent_name_invalid");
    }
}

#[test]
fn the_host_id_is_created_once_with_private_permissions() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("vm2-siwc-host-{}", Uuid::new_v4()));
    let ids: std::collections::HashSet<Uuid> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8).map(|_| s.spawn(|| host_id(&dir).unwrap())).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(ids.len(), 1, "concurrent first uses agree");
    let mode = std::fs::metadata(dir.join(HOST_ID_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "no temp file left"
    );
    // A damaged file is an error, never a silent new identity.
    std::fs::write(dir.join(HOST_ID_FILE), "garbage").unwrap();
    assert!(host_id(&dir).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_the_complete_callback_url_is_accepted() {
    let ok = parse_callback(&format!("  {}\n", callback("s1", CLIENT)))
        .ok()
        .unwrap();
    assert_eq!((ok.code.as_str(), ok.state.as_str()), ("code-1", "s1"));
    assert_eq!(ok.client_id.as_deref(), Some(CLIENT));
    for bad in [
        "code-1",
        "code-1#s1",
        "https://127.0.0.1:1455/auth/callback?code=c&state=s",
        "http://localhost:1455/auth/callback?code=c&state=s",
        "http://127.0.0.1:1456/auth/callback?code=c&state=s",
        "http://127.0.0.1:1455/auth/callback/?code=c&state=s",
        "http://user@127.0.0.1:1455/auth/callback?code=c&state=s",
        "http://127.0.0.1:1455/auth/callback?code=c",
        "http://127.0.0.1:1455/auth/callback?state=s",
        "http://127.0.0.1:1455/auth/callback?code=&state=s",
        "http://127.0.0.1:1455/auth/callback?code=c&code=d&state=s",
        "http://127.0.0.1:1455/auth/callback?code=c&state=s&state=t",
        "http://127.0.0.1:1455/auth/callback?code=c&state=s#frag",
    ] {
        assert_eq!(
            code(parse_callback(bad)).1,
            "siwc_callback_invalid",
            "{bad}"
        );
    }
    let denied = format!("{REDIRECT_URI}?error=access_denied&state=s");
    assert_eq!(code(parse_callback(&denied)).1, "siwc_authorization_denied");
}

#[tokio::test]
async fn a_callback_of_another_sign_in_is_refused_before_any_request() {
    let f = fixture().await;
    seed_codex_vm(&f.rt, "vm-c-02", local_slot("vm-c-02"));
    let session = f.generate("vm-c-01").await.unwrap();
    let state = session["state"].as_str().unwrap();
    let good = callback(state, CLIENT);

    let wrong_state = f
        .exchange("vm-c-01", &session, &callback("other", CLIENT))
        .await;
    assert_eq!(code(wrong_state).1, "state_mismatch");
    let wrong_slot = f.exchange("vm-c-02", &session, &good).await;
    assert_eq!(code(wrong_slot).1, "session_vm_mismatch");
    for client in ["", BOOTSTRAP_CLIENT, "app%2F..%2Fevil"] {
        let bad = f
            .exchange("vm-c-01", &session, &callback(state, client))
            .await;
        assert_eq!(code(bad).1, "siwc_callback_invalid", "client_id={client}");
    }
    let unknown = f
        .exchange("vm-c-01", &json!({ "session_id": "missing" }), &good)
        .await;
    assert_eq!(code(unknown).1, "session_expired");
    let session_id = session["session_id"].as_str().unwrap();
    if let Some(s) = f.siwc.sessions.0.lock().get_mut(session_id) {
        s.created_at_ms -= SESSION_TTL_MS + 1;
    }
    let expired = f.exchange("vm-c-01", &session, &good).await;
    assert_eq!(code(expired).1, "session_expired");

    assert!(f.mock.hits.lock().is_empty());
    f.assert_not_signed_in("vm-c-01", "refused callback");
}

/// Every case breaks exactly one rule of an otherwise valid answer.
#[tokio::test]
async fn an_answer_that_breaks_one_rule_is_refused_and_not_stored() {
    type Edit = fn(&mut Value, &mut Value);
    let f = fixture().await;
    let rejected = "siwc_rejected";
    let cases: [(&str, &str, Edit); 19] = [
        ("nonce", rejected, |c, _| c["nonce"] = json!("other")),
        ("no nonce", rejected, |c, _| c["nonce"] = Value::Null),
        ("issuer", rejected, |c, _| {
            c["iss"] = json!("https://auth.openai.com/")
        }),
        ("audience", rejected, |c, _| c["aud"] = json!("app_other")),
        ("audiences without azp", rejected, |c, _| {
            c["aud"] = json!([CLIENT, "app_other"]);
        }),
        ("azp", rejected, |c, _| c["azp"] = json!("app_other")),
        ("expired", rejected, |c, _| c["exp"] = json!(now_sec() - 60)),
        ("issued in the future", rejected, |c, _| {
            c["iat"] = json!(now_sec() + 60);
        }),
        ("not valid yet", rejected, |c, _| {
            c["nbf"] = json!(now_sec() + 60)
        }),
        ("empty subject", rejected, |c, _| c["sub"] = json!(" ")),
        ("unsigned", rejected, |c, a| {
            let signed = sign(&json!({ "alg": "none", "kid": "k1" }), c);
            a["id_token"] = json!(signed);
        }),
        ("unknown key", rejected, |c, a| {
            a["id_token"] = json!(sign(&json!({ "alg": "RS256", "kid": "k2" }), c));
        }),
        ("changed claims", rejected, |c, a| {
            let (genuine, mut other) = (id_token(c), c.clone());
            other["sub"] = json!("user-evil");
            let (genuine, other) = (
                genuine.rsplit_once('.').unwrap().1.to_owned(),
                id_token(&other),
            );
            a["id_token"] = json!(format!("{}.{genuine}", other.rsplit_once('.').unwrap().0));
        }),
        ("no id token", rejected, |_, a| a["id_token"] = Value::Null),
        ("no refresh token", rejected, |_, a| {
            a["refresh_token"] = json!("")
        }),
        ("token type", rejected, |_, a| {
            a["token_type"] = json!("mac")
        }),
        ("lifetime", rejected, |_, a| a["expires_in"] = json!(0)),
        ("no scope", rejected, |_, a| a["scope"] = Value::Null),
        ("no sharing scope", "siwc_sharing_disabled", |_, a| {
            a["scope"] = json!("openid profile email offline_access resource.invoke");
        }),
    ];
    for (why, expected, edit) in cases {
        let refused = f.sign_in_with("vm-c-01", edit).await;
        assert_eq!(code(refused), (400, expected.to_owned()), "{why}");
        f.assert_not_signed_in("vm-c-01", why);
    }
    // The unedited answer passes, and so do several audiences with a matching `azp`.
    f.sign_in_with("vm-c-01", |c, _| {
        c["aud"] = json!([CLIENT, "app_other"]);
        c["azp"] = json!(CLIENT);
    })
    .await
    .unwrap();
    f.sign_in("vm-c-01").await;
}

#[tokio::test]
async fn the_code_is_not_spent_while_the_signing_keys_are_unavailable() {
    use std::sync::atomic::Ordering;
    let f = fixture().await;
    let session = f.generate("vm-c-01").await.unwrap();
    let url = callback(session["state"].as_str().unwrap(), CLIENT);
    f.mock.jwks_down.store(true, Ordering::SeqCst);
    let failed = f.exchange("vm-c-01", &session, &url).await;
    assert_eq!(code(failed), (502, "siwc_unavailable".into()));
    assert!(f.mock.token_requests().is_empty());

    // The same callback works once the keys are back, and then never again.
    f.mock.jwks_down.store(false, Ordering::SeqCst);
    let nonce = query(session["auth_url"].as_str().unwrap())["nonce"].clone();
    let token = id_token(&claims(Some(&nonce)));
    f.mock.push(200, &answer(1, Some(token)));
    f.exchange("vm-c-01", &session, &url).await.unwrap();
    let form = &f.mock.token_requests()[0];
    for (key, expected) in [
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT),
        ("code", "code-1"),
        ("redirect_uri", REDIRECT_URI),
        ("resource", RESOURCE),
    ] {
        assert_eq!(form[key], expected, "{key}");
    }
    let challenge = &query(session["auth_url"].as_str().unwrap())["code_challenge"];
    assert_eq!(&sha256_b64url(&form["code_verifier"]), challenge);
    let replay = f.exchange("vm-c-01", &session, &url).await;
    assert_eq!(code(replay).1, "session_expired");
    assert_eq!(f.mock.token_requests().len(), 1);
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Tokens exist in `siwc-credentials.json` and nowhere else; the slot is not a Codex account.
#[tokio::test]
async fn a_signed_in_slot_keeps_its_tokens_private_and_stays_out_of_dispatch() {
    use std::os::unix::fs::PermissionsExt as _;
    let log = Log::default();
    let writer = log.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let f = fixture().await;
    let mut said = f.sign_in("vm-c-01").await.to_string();
    f.mock.push(200, &answer(2, None));
    said += &f.refresh("vm-c-01").await.unwrap().to_string();
    f.mock
        .push(503, &json!({ "error": "secret-rt-2 overloaded" }));
    f.mock.push(
        400,
        &json!({ "error": "invalid_grant", "error_description": "secret-rt-2" }),
    );
    for _ in 0..2 {
        let e = f.refresh("vm-c-01").await.unwrap_err();
        said += &format!("{} {} {:?}", e.code, e.message, e.data);
        // A log line first reached by a parallel test was switched off for lack of a subscriber
        // there; by now it exists, so the second failure is certain to be recorded.
        tracing::callsite::rebuild_interest_cache();
    }

    let mode = std::fs::metadata(f.file("vm-c-01"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(f.stored("vm-c-01").refresh_token, "secret-rt-2");
    let vm = f.vm("vm-c-01");
    for (place, text) in [
        ("answers", said),
        ("vm.json", vm.to_string()),
        ("log", String::from_utf8(log.0.lock().clone()).unwrap()),
    ] {
        assert!(!text.is_empty(), "{place}");
        assert!(!text.contains("secret-"), "{place}: {text}");
    }
    let siwc = vm["codex"]["siwc"].as_object().unwrap();
    let mut keys: Vec<_> = siwc.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "client_id",
            "earliest_refresh_at",
            "email",
            "enabled",
            "expires_at",
            "refresh_error",
            "refreshed_at",
            "scopes",
            "subject",
        ]
    );

    assert!(
        !f.siwc
            .slot_dir("vm-c-01")
            .join("codex-credentials.json")
            .exists()
    );
    assert_eq!(vm["unschedulable"]["reason"], "no_credential");
    assert_eq!(vm["schedulable"], false);
    assert_eq!(vm["codex"]["installation_id"], "iid");
    // Dispatch, usage and health probes all start from this presence check.
    assert!(!has_codex_credential(&f.dir, &vm));
    assert!(!crate::cp_wire::slotexec::has_schedulable_credential(
        &f.dir, &vm
    ));
    let view = summarize_vm_with_routing(&vm, 0.0, None);
    assert!(!vm2_oauth::usage_monitor::is_usage_probe_target(
        &view, true
    ));
    let mut codex = view.clone();
    codex["has_token"] = json!(true);
    assert!(vm2_oauth::usage_monitor::is_usage_probe_target(
        &codex, true
    ));
}

/// A host that only the SOCKS5 server can resolve: the requests can leave through the slot's exit
/// only, and nothing but the authorization server is contacted.
#[tokio::test]
async fn every_request_leaves_through_the_exit_of_the_slot() {
    let f = fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let exit = listener.local_addr().unwrap();
    let hosts = Arc::new(Mutex::new(Vec::<String>::new()));
    let (seen, target) = (Arc::clone(&hosts), f.address);
    let socks = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut head = [0u8; 2];
                client.read_exact(&mut head).await.unwrap();
                let mut methods = vec![0u8; head[1] as usize];
                client.read_exact(&mut methods).await.unwrap();
                client.write_all(&[5, 0]).await.unwrap();
                let mut request = [0u8; 5];
                client.read_exact(&mut request).await.unwrap();
                assert_eq!(request[3], 3, "the exit resolves the host");
                let mut host = vec![0u8; request[4] as usize + 2];
                client.read_exact(&mut host).await.unwrap();
                host.truncate(request[4] as usize);
                seen.lock().push(String::from_utf8(host).unwrap());
                let mut upstream = tokio::net::TcpStream::connect(target).await.unwrap();
                client
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    let (dir, rt) = siwc_runtime(
        "http://auth.openai.invalid/jwks".into(),
        "http://auth.openai.invalid/token".into(),
    )
    .await;
    let mut slot = local_slot("vm-c-01");
    slot["proxy"] = json!({ "id": "px-1", "url": format!("socks5://{exit}") });
    seed_codex_vm(&rt, "vm-c-01", slot);
    let mut unbound = local_slot("vm-c-02");
    unbound["proxy"] = Value::Null;
    seed_codex_vm(&rt, "vm-c-02", unbound);
    let g = Fixture {
        siwc: rt.siwc(),
        dir,
        rt,
        mock: Arc::clone(&f.mock),
        server: tokio::spawn(async {}),
        address: f.address,
    };
    g.sign_in("vm-c-01").await;
    f.mock.push(200, &answer(2, None));
    g.refresh("vm-c-01").await.unwrap();
    assert_eq!(g.stored("vm-c-01").refresh_token, "secret-rt-2");
    let hosts = std::mem::take(&mut *hosts.lock());
    assert!(!hosts.is_empty());
    assert!(
        hosts.iter().all(|h| h == "auth.openai.invalid"),
        "{hosts:?}"
    );

    // Without an exit nothing is sent at all.
    let before = f.mock.hits.lock().len();
    let refused = g.sign_in_with("vm-c-02", |_, _| {}).await;
    assert_eq!(code(refused), (400, "proxy_required".into()));
    assert_eq!(f.mock.hits.lock().len(), before);
    socks.abort();
}

#[tokio::test]
async fn identity_drift_is_cleared_by_siwc_reauthorization_but_not_token_refresh() {
    use scheduler_proto::{
        BootstrapRequest, ConfigSyncRequest, CredentialHealthMode, HealthObserveRequest, Role,
    };
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    let key = "codex_vm:vm-c-01";
    let engine = &f.rt.engine;
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "siwc".into(),
        role: Role::Leader,
        config_snapshot: serde_json::from_value(json!({
            "nodes":[{"node_key":key,"node_id":"vm-c-01","node_type":"codex_vm","provider":"openai"}]
        })).unwrap(),
        ..Default::default()
    });
    let drift = || {
        engine.observe_health(HealthObserveRequest {
            node_key: key.into(),
            source: "inference".into(),
            http_status: Some(409),
            error_code: Some("principal_identity_drift".into()),
            ..Default::default()
        })
    };
    drift();
    assert!(engine.identity_drift_locked(key));
    f.edit_stored("vm-c-01", |c| c.refreshed_at -= DAY_MS);
    f.mock.push(200, &answer(2, None));
    assert_eq!(f.refresh("vm-c-01").await.unwrap()["refreshed"], true);
    assert!(engine.identity_drift_locked(key));
    f.sign_in("vm-c-01").await;
    assert!(!engine.identity_drift_locked(key));

    let switch = |config_version, mode| {
        let mut config_snapshot = engine.config_snapshot().raw.clone();
        config_snapshot.credential_health.codex = mode;
        engine.sync_config(ConfigSyncRequest {
            config_version,
            config_snapshot,
        });
    };
    drift();
    assert!(engine.identity_drift_locked(key));
    switch(2, CredentialHealthMode::Shadow);
    assert!(!engine.identity_drift_locked(key));
    f.sign_in("vm-c-01").await;
    switch(3, CredentialHealthMode::Enforce);
    assert!(!engine.identity_drift_locked(key));
}

#[tokio::test]
async fn a_refresh_rotates_the_token_and_only_a_dead_grant_asks_for_a_new_sign_in() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    f.edit_stored("vm-c-01", |c| c.refreshed_at -= DAY_MS);
    let aged = f.stored("vm-c-01").refreshed_at;

    // No scope and no ID token: both keep their previous value.
    let mut next = answer(2, None);
    next["scope"] = Value::Null;
    next["earliest_refresh_at"] = json!(now_sec() - 10);
    f.mock.push(200, &next);
    let out = f.refresh("vm-c-01").await.unwrap();
    assert_eq!(out["refreshed"], true);
    assert_eq!(out["vm"]["has_token"], false);
    assert_eq!(out["vm"]["credential_mode"], "siwc");
    let form = f.mock.token_requests().pop().unwrap();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["client_id"], CLIENT);
    assert_eq!(form["refresh_token"], "secret-rt-1");
    assert_eq!(form["resource"], RESOURCE);
    let cred = f.stored("vm-c-01");
    assert_eq!(cred.access_token, "secret-at-2");
    assert_eq!(cred.refresh_token, "secret-rt-2");
    assert!(cred.refreshed_at > aged);
    assert!(cred.scopes.iter().any(|s| s == SHARING_SCOPE));
    assert!(cred.id_token.is_some());

    // Nothing that is not a structured OAuth refusal ends the grant.
    let file = std::fs::read(f.file("vm-c-01")).unwrap();
    f.mock.push(503, &json!({ "error": "invalid_grant_maybe" }));
    f.mock
        .answers
        .lock()
        .push_back((401, "invalid_grant".into()));
    f.mock
        .answers
        .lock()
        .push_back((200, "<html>sign in</html>".into()));
    for _ in 0..3 {
        let failed = f.refresh("vm-c-01").await;
        assert_eq!(code(failed), (502, "siwc_unavailable".into()));
        assert_eq!(std::fs::read(f.file("vm-c-01")).unwrap(), file);
        let error = &f.vm("vm-c-01")["codex"]["siwc"]["refresh_error"];
        assert_eq!(error, "unavailable");
    }
    // A success clears the mark, a refusal asks for a new sign-in and keeps the file.
    f.mock.push(200, &answer(3, None));
    f.refresh("vm-c-01").await.unwrap();
    assert_eq!(
        f.vm("vm-c-01")["codex"]["siwc"]["refresh_error"],
        Value::Null
    );
    f.mock.push(400, &json!({ "error": "invalid_grant" }));
    let dead = f.refresh("vm-c-01").await;
    assert_eq!(code(dead), (409, "siwc_reauth_required".into()));
    let vm = f.vm("vm-c-01");
    assert_eq!(vm["codex"]["siwc"]["refresh_error"], "reauth_required");
    assert_eq!(vm["unschedulable"]["reason"], "no_credential");
    // The same account signs in again on the same slot.
    f.sign_in("vm-c-01").await;
    assert_eq!(
        f.vm("vm-c-01")["codex"]["siwc"]["refresh_error"],
        Value::Null
    );
}

#[tokio::test]
async fn a_refresh_for_another_account_is_not_stored() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    let mut other = claims(None);
    other["sub"] = json!("user-subject-2");
    f.mock.push(200, &answer(2, Some(id_token(&other))));
    let refused = f.refresh("vm-c-01").await;
    assert_eq!(code(refused), (409, "siwc_reauth_required".into()));
    assert_eq!(f.stored("vm-c-01").refresh_token, "secret-rt-1");
    f.mock.push(200, &answer(3, Some(id_token(&claims(None)))));
    f.refresh("vm-c-01").await.unwrap();
}

#[tokio::test]
async fn concurrent_refreshes_spend_the_token_once() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    let before = f.mock.token_requests().len();
    f.mock.push(200, &answer(2, None));
    let (a, b, c) = tokio::join!(
        f.refresh("vm-c-01"),
        f.refresh("vm-c-01"),
        f.refresh("vm-c-01")
    );
    for out in [a, b, c] {
        assert_eq!(out.unwrap()["refreshed"], true);
    }
    assert_eq!(f.mock.token_requests().len(), before + 1);
    assert_eq!(f.stored("vm-c-01").refresh_token, "secret-rt-2");
}

/// A closed browser tab drops the request future; the rotated token must still reach the file.
#[tokio::test]
async fn a_dropped_request_does_not_lose_the_rotated_token() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    let before = f.mock.token_requests().len();
    f.mock.push(200, &answer(2, None));
    {
        let refresh = f.refresh("vm-c-01");
        tokio::pin!(refresh);
        while f.mock.token_requests().len() == before {
            tokio::select! {
                _ = &mut refresh => panic!("finished before it was dropped"),
                () = tokio::time::sleep(Duration::from_millis(1)) => {}
            }
        }
    }
    for _ in 0..200 {
        if f.stored("vm-c-01").refresh_token == "secret-rt-2" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the rotated refresh token was lost");
}

#[tokio::test]
async fn a_refresh_before_the_allowed_time_sends_nothing() {
    let f = fixture().await;
    let at = now_sec() + 600;
    f.sign_in_with("vm-c-01", |_, a| a["earliest_refresh_at"] = json!(at))
        .await
        .unwrap();
    let vm = f.vm("vm-c-01");
    assert_eq!(vm["codex"]["siwc"]["earliest_refresh_at"], json!(at * 1000));
    let before = f.mock.hits.lock().len();
    let early = f.refresh("vm-c-01").await;
    assert_eq!(code(early), (409, "siwc_refresh_too_early".into()));
    assert_eq!(f.mock.hits.lock().len(), before);
    assert_eq!(
        f.vm("vm-c-01")["codex"]["siwc"]["refresh_error"],
        Value::Null
    );
}

#[tokio::test]
async fn codex_and_siwc_credentials_can_share_a_slot() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    assert!(f.siwc.refuse_codex("vm-c-01").is_ok());
    let tokens = json!({ "access_token": "at", "refresh_token": "rt" });
    write_codex_accounts(&f.dir, "vm-c-01", &[tokens]).unwrap();
    assert!(
        f.siwc
            .slot_dir("vm-c-01")
            .join("codex-credentials.json")
            .exists()
    );
    assert!(f.file("vm-c-01").exists());
    assert!(f.generate("vm-c-01").await.is_ok());
}

#[tokio::test]
async fn inference_credential_refreshes_a_near_expiry_token_once() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    f.siwc
        .patch_metadata("vm-c-01", |current| {
            let mut next = current.unwrap_or_else(|| json!({}));
            next["enabled"] = json!(true);
            Some(next)
        })
        .unwrap();
    f.set_test_proxy("vm-c-01");
    f.edit_stored("vm-c-01", |credential| {
        credential.expires_at = CpRoutesState::now_ms() + 30_000;
        credential.earliest_refresh_at = None;
    });
    let before = f.mock.token_requests().len();
    f.mock.push(200, &answer(2, None));
    let (a, b, c) = tokio::join!(
        f.siwc.inference_credential("vm-c-01"),
        f.siwc.inference_credential("vm-c-01"),
        f.siwc.inference_credential("vm-c-01"),
    );
    for result in [a, b, c] {
        assert_eq!(result.unwrap().access_token, "secret-at-2");
    }
    assert_eq!(f.mock.token_requests().len(), before + 1);
    assert_eq!(f.stored("vm-c-01").refresh_token, "secret-rt-2");
}

#[tokio::test]
async fn inference_auth_failure_stops_the_current_siwc_slot() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    f.siwc
        .patch_metadata("vm-c-01", |current| {
            let mut next = current.unwrap_or_else(|| json!({}));
            next["enabled"] = json!(true);
            Some(next)
        })
        .unwrap();
    f.set_test_proxy("vm-c-01");
    f.siwc
        .report_inference_status("vm-c-01", StatusCode::UNAUTHORIZED);
    let vm = f.vm("vm-c-01");
    assert_eq!(vm["codex"]["siwc"]["refresh_error"], REAUTH_REQUIRED);
    assert_eq!(vm["unschedulable"]["reason"], "oauth_revoked");
    match f.siwc.inference_credential("vm-c-01").await {
        Err(error) => assert_eq!(error, SiwcCredentialError::ReauthRequired),
        Ok(_) => panic!("reauth-required SIWC slot must not yield a request credential"),
    }
}

#[tokio::test]
async fn inference_auth_failure_keeps_a_dual_credential_slot_schedulable() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    f.siwc
        .patch_metadata("vm-c-01", |current| {
            let mut next = current.unwrap_or_else(|| json!({}));
            next["enabled"] = json!(true);
            Some(next)
        })
        .unwrap();
    write_codex_accounts(
        &f.dir,
        "vm-c-01",
        &[json!({"access_token":"codex-at", "refresh_token":"codex-rt"})],
    )
    .unwrap();
    f.clear_no_credential_marker("vm-c-01");
    f.set_test_proxy("vm-c-01");

    f.siwc.report_inference_error(
        "vm-c-01",
        StatusCode::UNAUTHORIZED,
        Some("subscription_sharing_invalid_user"),
        None,
    );
    let vm = f.vm("vm-c-01");
    assert_eq!(vm["codex"]["siwc"]["enabled"], true);
    assert_eq!(vm["codex"]["siwc"]["refresh_error"], REAUTH_REQUIRED);
    assert_eq!(vm["unschedulable"], Value::Null);
    assert_eq!(vm["schedulable"], true);
}

#[tokio::test]
async fn reauthorization_clears_oauth_revoked_but_preserves_siwc_enabled() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    f.siwc
        .patch_metadata("vm-c-01", |current| {
            let mut next = current.unwrap_or_else(|| json!({}));
            next["enabled"] = json!(true);
            Some(next)
        })
        .unwrap();
    f.siwc
        .report_inference_status("vm-c-01", StatusCode::UNAUTHORIZED);
    let revoked = f.vm("vm-c-01");
    assert_eq!(revoked["codex"]["siwc"]["enabled"], true);
    assert_eq!(revoked["unschedulable"]["reason"], "oauth_revoked");

    f.sign_in("vm-c-01").await;
    let recovered = f.vm("vm-c-01");
    assert_eq!(recovered["codex"]["siwc"]["enabled"], true);
    assert_eq!(recovered["codex"]["siwc"]["refresh_error"], Value::Null);
    assert_eq!(recovered["unschedulable"], Value::Null);
    assert_eq!(recovered["schedulable"], true);
}

#[tokio::test]
async fn reauthorization_clears_user_not_eligible_stop_marker() {
    let f = fixture().await;
    f.sign_in("vm-c-01").await;
    f.siwc
        .patch_metadata("vm-c-01", |current| {
            let mut next = current.unwrap_or_else(|| json!({}));
            next["enabled"] = json!(true);
            Some(next)
        })
        .unwrap();
    f.clear_no_credential_marker("vm-c-01");
    f.set_test_proxy("vm-c-01");
    f.siwc.report_inference_error(
        "vm-c-01",
        StatusCode::FORBIDDEN,
        Some("subscription_sharing_user_not_eligible"),
        Some("fixture eligibility"),
    );
    let stopped = f.vm("vm-c-01");
    assert_eq!(
        stopped["unschedulable"]["reason"],
        "subscription_sharing_user_not_eligible"
    );

    f.sign_in("vm-c-01").await;
    let recovered = f.vm("vm-c-01");
    assert_eq!(recovered["codex"]["siwc"]["enabled"], true);
    assert_eq!(recovered["codex"]["siwc"]["refresh_error"], Value::Null);
    assert_eq!(recovered["unschedulable"], Value::Null);
    assert_eq!(recovered["schedulable"], true);
}

/// A Codex import that lands between the link and the callback coexists without either file being overwritten.
#[tokio::test]
async fn a_slot_filled_during_the_sign_in_is_not_overwritten() {
    let f = fixture().await;
    let session = f.generate("vm-c-01").await.unwrap();
    let account = json!({ "access_token": "at", "refresh_token": "rt" });
    write_codex_accounts(&f.dir, "vm-c-01", &[account]).unwrap();
    f.set_test_proxy("vm-c-01");
    let nonce = query(session["auth_url"].as_str().unwrap())["nonce"].clone();
    let claims = claims(Some(&nonce));
    f.mock.push(200, &answer(1, Some(id_token(&claims))));
    let url = callback(session["state"].as_str().unwrap(), CLIENT);
    let refused = f.exchange("vm-c-01", &session, &url).await;
    assert!(
        refused.is_ok(),
        "SIWC and Codex credentials use separate files"
    );
    assert!(f.file("vm-c-01").exists());
    assert!(
        f.siwc
            .slot_dir("vm-c-01")
            .join("codex-credentials.json")
            .exists()
    );
}

#[tokio::test]
async fn a_siwc_document_is_not_a_codex_credential_file() {
    let f = fixture().await;
    let vm = json!({ "id": "vm-c-01" });
    let account = json!({
        "authenticationKind": "siwc", "access_token": "at", "refresh_token": "rt",
    });
    let text = account.to_string();
    for body in [
        account.clone(),
        json!({ "data": text }),
        json!({ "raw": text }),
        json!({ "accounts": [account] }),
        json!({ "access_token": "at", "refresh_token": "rt", "ext_agent_host_id": "urn:uuid:1" }),
    ] {
        let refused = f.rt.codex_import_credential(&vm, &body, "", "admin").await;
        assert_eq!(code(refused), (400, "siwc_document".into()), "{body}");
    }
    assert!(
        !f.siwc
            .slot_dir("vm-c-01")
            .join("codex-credentials.json")
            .exists()
    );
    assert!(!is_siwc_document(
        &json!({ "authenticationKind": "oauth", "access_token": "at" })
    ));
}

#[tokio::test]
async fn the_keep_alive_refreshes_only_what_is_due() {
    let f = fixture().await;
    let ids = [
        "vm-c-01", "vm-c-02", "vm-c-03", "vm-c-04", "vm-c-05", "vm-c-06",
    ];
    for id in &ids[1..] {
        seed_codex_vm(&f.rt, id, local_slot(id));
    }
    for id in &ids[..5] {
        f.sign_in(id).await;
    }
    let now = CpRoutesState::now_ms();
    // 01 is due by a margin that still leaves 02 under 7 days, 03 may not refresh yet, 04 needs a
    // new sign-in, 05 is due but fails, 06 has no sign-in.
    let age = |id: &str, ms: i64| f.edit_stored(id, |c| c.refreshed_at = now - ms);
    age("vm-c-01", 7 * DAY_MS);
    age("vm-c-02", 7 * DAY_MS - 60_000);
    age("vm-c-03", 20 * DAY_MS);
    f.edit_stored("vm-c-03", |c| c.earliest_refresh_at = Some(now + 60_000));
    age("vm-c-04", 20 * DAY_MS);
    f.siwc.mark_refresh_error("vm-c-04", REAUTH_REQUIRED);
    age("vm-c-05", 20 * DAY_MS);

    let before = f.mock.token_requests().len();
    assert_eq!(f.rt.siwc_keepalive(now, || true).await, (0, 0));
    assert_eq!(
        f.mock.token_requests().len(),
        before,
        "a stopping pass sends nothing"
    );

    f.mock.push(200, &answer(2, None));
    f.mock.push(502, &json!({}));
    assert_eq!(f.rt.siwc_keepalive(now, || false).await, (1, 1));
    assert_eq!(f.mock.token_requests().len(), before + 2);
    let refresh_token = |id: &str| f.stored(id).refresh_token;
    assert_eq!(refresh_token("vm-c-01"), "secret-rt-2");
    for id in &ids[1..5] {
        assert_eq!(refresh_token(id), "secret-rt-1", "{id}");
    }

    // The next daily pass retries the failed slot and leaves the refreshed one alone.
    f.mock.push(200, &answer(3, None));
    let next_day = now + 1;
    assert_eq!(f.rt.siwc_keepalive(next_day, || false).await, (1, 0));
    assert_eq!(refresh_token("vm-c-05"), "secret-rt-3");
    assert_eq!(f.rt.siwc_keepalive(next_day, || false).await, (0, 0));
}
