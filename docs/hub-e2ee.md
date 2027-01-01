# Encrypted Hub access

The [Hub owner](hub.md) approves hosts and viewers. Each host enrolls with
a signing key for its tunnel and a separate Noise key for encrypted sessions.
Its saved enrollment receipt binds the Hub origin, host UUID, address and
Noise public key. The connector signs a fresh challenge each time it connects.
The Hub sends the connector a current list of authorized viewer keys.

```text
Browser or app ⇄ encrypted relay or direct WebRTC ⇄ connector → local daemon or Viewer API
```

The Hub supplies the first machine key to a trusted viewer. The viewer pins
that key locally even if the machine later disappears from its directory.
The connector checks device access when opening the encrypted channel, on
every request and during active streams. Expiry, revocation or losing the Hub
connection invalidates grants on both transports.

The Hub sees registration metadata, IP addresses, timing and encrypted record
sizes. Request and response plaintext stays on the endpoints. The operator
can grant access to another device, and controls the browser code that
handles decrypted content. Use a Hub you trust with both responsibilities.

## Protocol boundaries

The standard `Noise_IK_25519_ChaChaPoly_BLAKE2s` protocol is implemented by
`snow`. The client authenticates the saved host encryption key. The host verifies the
viewing device's key and checks its authorization. Both endpoints derive their
traffic keys after the handshake.

A viewer authenticates each physical machine connection once. Commands and live
events use numbered streams inside that channel. Browser and
desktop clients also negotiate their direct path through the authenticated
relay. The first request on the new physical path performs a fresh handshake.

Each connection admits up to 16 concurrent streams. New stream IDs increase
monotonically. Each response has its own eight-record credit window. A slow
reader can pause a transfer while other commands continue. Requests up to
1 MiB are fragmented into bounded records. The connector checks device trust
and route permissions as it admits work and monitors active connections for
revocation. Physical disconnection ends its streams. A lost command response
is reported as uncertain, and only a read-only event listener reconnects
automatically.

The Hub accepts browser connections only from the configured origin.
Native connections omit the browser Origin header. The Hub bounds anonymous
channels globally and per host. Keep HTTPS and WebSocket forwarding enabled
and rate limit upgrades. See [transports](hub-transports.md) and
[host enrollment](hub-enrollment.md).
