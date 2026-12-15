//! vm2d proxy pool probes (plan PROBE) — the network side of `vm/proxy-pool.mjs`.
//!
//! | Node | here |
//! |---|---|
//! | `_socksProbe` :2219, `_httpProbe` :2464, `FORWARDER_CONNECT_TARGETS` :114, `forwarderDnsQuery` :121 | [`handshake`] |
//! | `tls.connect` (forwarder liveness / verified) | [`tls`] |
//! | `net.connect`, Node error texts, `socket.setTimeout` | [`nodeio`] |
//! | socks 2.8.9 / https-proxy-agent 9.1.0 client tunnels | [`agent`] |
//! | node-fetch 2.7 GET (request bytes, head, chunked / gzip body) | [`httpc`] |
//! | `measureHttpsTtfb` / `classifyLatencyError` (proxy-latency.mjs) | [`latency`] |
//! | `measureNodeLatency` / `parseNodeCurl` (cluster/node-latency-probe.mjs) | [`nodelat`] |
//! | `probeAnthropicThroughProxy` / `probeAnthropicDirect` | [`anthropic`] |
//! | `lookupProxyGeo` / `lookupProxyGeoV6` / `normalizeGeoPayload` (proxy-geo.mjs) | [`geo`] |
//! | V8 `JSON.parse` error text | [`jsonerr`] |
//! | `ProxyPool` probe orchestration (probeOne, _probeRow, node sites, probeAll, anthropic, geo) | [`probe`] |
//! | panel `ProxyNet` + S9 `ProxyProbePort` adapters, `fillVmTimezoneFromExit` | [`wiring`] |
//!
//! Departures from Node: `DIFFERENCES.md` (the death / stop / resume rules are listed there
//! with the golden scenario that proves each).
//!
//! Safety invariant: nothing here changes which exit a slot uses. Verdicts go through vm2-slot
//! `Pool::apply_probe_result` (row health + schedule holds only).

pub mod agent;
pub mod anthropic;
pub mod geo;
pub mod handshake;
pub mod httpc;
pub mod jsonerr;
pub mod latency;
pub mod nodeio;
pub mod nodelat;
pub mod probe;
pub mod tls;
pub mod wiring;
