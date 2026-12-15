# HTTP hostname routing on a shared port

A listener can serve multiple HTTP hostnames over one TCP port. For HTTPS, TLS must end at FerrumProxy and its certificate must cover every public hostname. Opaque TLS/SNI passthrough routing is not provided by these HTTP mappings.

```yaml
listeners:
  - bind: 0.0.0.0
    tcp: 443
    haproxy: true
    https:
      enabled: true
      letsEncryptDomains: [play.pexserver.com, share.pexserver.com]
      certPath: /etc/letsencrypt/live/play.pexserver.com/fullchain.pem
      keyPath: /etc/letsencrypt/live/play.pexserver.com/privkey.pem
    targets:
      - { host: 100.83.127.8, tcp: 8123 }
    httpMappings:
      - hostname: share.pexserver.com
        path: /
        target: { host: 100.69.76.52, tcp: 8100 }
```

GUI: select the web instance → Settings → Routes → **HTTP Host & Path Mappings**. Add the optional hostname, external path, target host and port. A plain IP target preserves the original HTTP Host; use this for applications that enforce their public origin. URL targets retain the existing Host/path rewrite behavior.

Hostname comparison is exact and case-insensitive; the HTTP Host's port and trailing dot are ignored. Wildcards, schemes and ports are not accepted in the mapping hostname. Host-specific mappings take priority over path-only mappings; within that group the longest path wins. Segment boundaries are respected (`/docs` does not match `/docstring`). The normal target list remains the fallback for legacy listeners. Listeners opting into per-mapping PROXY v2 use explicit host/path routing only (see below).

The initial request header is assembled across TCP reads with a 32KiB bound and the existing initial-data timeout. Duplicate Host, folded headers and inconsistent absolute-form request authorities are rejected. Public host routers reject incoming PROXY prefaces; backend PROXY v2 is generated from the accepted client connection, preventing client-IP spoofing at the FileShare trust boundary.

By default, routing selects the backend once per HTTP/1.1 TCP connection. The connection is then streamed with backpressure, including Range downloads, chunked requests and upgrade traffic. Do not multiplex different users/hosts onto one PROXY connection. Backends must enforce their own authentication, authorization and expected Host; routing is not an authorization boundary. TLS advertises HTTP/1.1 to avoid HTTP/2 origin coalescing across routes.

When adding a hostname, list both the existing and new domains in the GUI's Let's Encrypt domain field and use **Check / Obtain Certificate**. The GUI checks actual SAN coverage and expands an existing certificate when needed. Keep port 80 available for the configured HTTP-01 renewal method. The HTTPS listener checks for renewed certificate/key files every 60 seconds and reloads valid replacements for new connections. Existing sessions continue; a malformed replacement leaves the active certificate in use.

## Optional: PROXY v2 and HTTP identity on the same listener

`sendProxyV2` is a per-`httpMappings` boolean, default **false**. For example, a
TLS-terminating FerrumProxy listener can send the apex to a PROXY-aware
receiver and use ordinary HTTP with a single authoritative XFF for its siblings:

```yaml
haproxy: false
httpMappings:
  - hostname: example.com
    path: /
    sendProxyV2: true
    target: { host: 192.0.2.10, tcp: 8891 }
  - hostname: blog.example.com
    path: /
    overwriteXForwardedFor: true
    target: { host: 192.0.2.11, tcp: 8080 }
  - hostname: api.example.com
    path: /v1
    overwriteXForwardedFor: true
    target: { host: 192.0.2.12, tcp: 8080 }
```

* Each selected v2 request opens a fresh origin connection. Before the HTTP
  bytes it sends one binary PROXY v2 TCP preface from the accepted TCP peer
  (or Retry-validated HTTP/3 peer). Incoming forwarding identity headers are
  stripped, not copied or used to construct the preface. The Host is preserved.
  The same request framing and upgrade restrictions as XFF below apply.
* Do not enable both options on the same mapping or mix either option with
  listener-wide `haproxy: true`. A protected IP:port pair cannot be shared
  with another identity mode, other raw routes or fallbacks in this config.
  The exact-host, direct-origin and trust-boundary rules below apply to both.
* On a listener with **any** `sendProxyV2` mapping, use explicit host and path
  mappings for all HTTP sites. An unknown host or unmatched path on the
  initial request cannot use a path-only or listener fallback: it gets 421.
  In the example, `api.example.com/v1` routes normally; `api.example.com/`
  is deliberately unmapped and returns 421. An existing explicit
  `hostname: api.example.com`, `path: /` still routes `/` to its own backend.
* The receiver must restrict the **actual socket peer** to the authorized
  relay before parsing PROXY v2, then supply the decoded identity to its
  application. Never send the prefix to a plain HTTP listener. Do not enable
  receiver trust while testing an unknown or outdated sender.
* Back up the old binaries, service inventory and matching config first.
  Deploy and verify the new core **before** enabling these options. Old
  parsers may silently ignore unknown keys: the v2 receiver will reject
  plain HTTP, and HTTP identity policies may not execute. Restore matching
  binaries and config together; never roll back only the executable.

## Optional: authoritative client address for a dedicated HTTP origin

`overwriteXForwardedFor` is **off by default** and belongs to one entry in
`httpMappings`, not to the listener. Example fragment for an existing HTTPS
listener terminating TLS at FerrumProxy:

```yaml
haproxy: false
httpMappings:
  - hostname: site.example
    path: /
    overwriteXForwardedFor: true
    target: { host: 192.0.2.10, tcp: 8890 }
  - hostname: blog.example
    path: /
    target: { host: 192.0.2.11, tcp: 8080 }
```

* Use a unique, exact hostname/path and a dedicated HTTP origin specified as a
  literal IP plus TCP port (not an HTTP(S) URL). Other hosts, path siblings and
  a default route may share the same listener; their backend address and port
  **pair** must differ from the protected endpoint. The config rejects direct
  overlaps, invalid combinations and duplicate route keys at startup. Ordinary
  TCP/HTTP routes resolving to a protected endpoint cannot forward data to it.
  Keep it unreachable via other proxies, aliases, NAT, shared tunnels and other
  processes/instances too. This setting does not make an IP into authentication.
* No incoming PROXY protocol or client-provided header is trusted. `haproxy:
  true` emits a binary PROXY v2 prefix on the listener and is incompatible with
  this option. If siblings require it, **do not disable it globally**; provision
  a separate HTTP ingress instead. NetherNet listeners are also excluded.
* Every accepted HTTP/1.1 request (including pipelining and keep-alive) uses
  Hyper framing and a fresh HTTP/1.1 origin socket with `Connection: close`.
  Bodies stream with backpressure; Content-Length and chunked bodies are
  supported. Hop-by-hop fields and request trailers do not propagate. A route
  change on a protected connection, upgrades including WebSocket/h2c, CONNECT
  and unsupported HTTP versions are rejected, not spliced. Use separate legacy
  routes for upgrades. TLS ALPN stays HTTP/1.1; HTTP/2 was not enabled.
* HTTP/3, if already enabled, applies the policy to each stream separately
  using the QUIC Retry-validated transport peer (migration remains disabled).
  Both paths remove all incoming `X-Forwarded-*`, `Forwarded`, `X-Real-IP` and
  common IP aliases, then emit **one** `X-Forwarded-For` containing a bare,
  canonical IP (no port; mapped IPv4 normalized). Ordinary Host/authority,
  Origin, Referer, cookies and other end-to-end headers retain their values.
  The identity is the immediate client socket, not an IP behind another proxy.
* On the receiver, leave forwarding trust **off** until the deployed binary and
  exact route have been tested. Verify clean and duplicate input headers through
  the actual ingress with non-sensitive fixtures, including repeated requests,
  and independently determine the exact relay source IP seen by the receiver.
  Restrict the origin by network ACL; only trust a single valid IP value from
  that specific allowed peer, never the first entry of a list, an arbitrary
  header or a subnet. If the header is missing, invalid, repeated, or the
  sender is not trusted, use the transport peer (or reject). For the HomePC
  application set `TRUSTED_PROXIES` to the verified exact relay IP only after
  those checks; keep `PUBLIC_ORIGIN` pinned and Host/Origin/CSRF checks enabled.
* **Rollout / rollback:** back up the old binary and config. Let old connections
  drain and verify every route before enabling receiver trust. Older binaries
  may silently ignore unfamiliar YAML. Disable trust on the receiver **before**
  reverting the proxy binary, removing this option, or reassigning its origin.
  Recheck TLS and unaffected routes after both rollout and rollback.
