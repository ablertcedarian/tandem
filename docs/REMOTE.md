# Using tandem away from your desk

tandem's phone app, your other computers and the people you invite connect **directly** to the
machine that runs `tandemd`. Nothing goes through a tandem server: the phone opens a connection
to one of the daemon's own addresses and runs an end-to-end encrypted session over it. (A relay
for networks with no direct path is planned; it will be one more route in the same list.)

This guide covers setting up Tailscale, turning on network access, pairing an iPhone, managing
routes, and what someone on the same network can and cannot do. Design details: SPEC §10.1a
and `docs/M5-INTERFACES.md` §15.

## 1. Pick how the phone reaches the daemon

| Route | Works from | Setup |
|---|---|---|
| **Tailscale** (recommended) | anywhere the phone has internet | Tailscale on the computer and the phone, same tailnet |
| **This network (LAN)** | the same Wi-Fi only | none; iOS asks for the Local Network permission once. Container and VM bridges (Docker, k3s, libvirt, VMware) are never used |
| **Other address** | wherever that address is reachable | you name the IP (for example a VPN you run yourself) |

You can turn on several. Each one becomes a **route** in the pairing QR and in every invite; the
phone tries them in order (this machine, LAN, Tailscale IP, MagicDNS name, then any you added)
and keeps the first that answers.

### Tailscale setup

1. Install Tailscale on the machine that runs `tandemd` and sign in
   (<https://tailscale.com/download>). `tailscale status` should show it as connected.
2. Turn on **MagicDNS** in the Tailscale admin console (DNS page) if it is not already: the
   machine then has a stable name such as `studio.tail1234.ts.net` that survives IP changes.
3. On the iPhone, install the **Tailscale** app from the App Store, sign in to the **same
   tailnet**, and leave the VPN switch on. The MagicDNS name resolves only while it is on.
4. Optional: Tailscale ACLs can restrict which of your devices may reach the daemon's port
   (default 47821). tandem's own security does not depend on that (section 5).

tandem only **reads** Tailscale's state (`tailscale status --json`) to find the name and
addresses. It never runs `tailscale serve`, `funnel` or `cert`, and never changes your tailnet.

## 2. Turn on network access

On the daemon's machine, open **Settings → Network access** (owner only):

1. Tick **Tailscale**, **This network (LAN)**, or both. The page lists the addresses it found
   next to each (for example `100.101.102.103 (tailscale0)`), and the MagicDNS name. Only
   addresses Tailscale reports as this machine's count as Tailscale (a carrier-grade-NAT address
   in the same 100.64.0.0/10 range on another interface does not), and LAN skips container and
   VM bridges, so nothing on this machine's Docker or Kubernetes networks is exposed. Use
   **Other addresses** to name specific IPs instead; `0.0.0.0` or `::` binds every interface
   and is never chosen for you.
2. Change the **port** if 47821 is taken, then **Save port**.
3. Turn **Network access** on. The **Routes** list shows exactly what a QR or invite will
   carry. **Test** opens a connection from the window you are in and says whether it answered;
   a route that answers here may still be blocked from the phone (a firewall, guest Wi-Fi).

Network access is **off by default**. Turning it off, or unticking an address, closes every
session that came in on it; connected phones move to another route or show as offline.

Optional TLS: set `network.direct.tls_cert` and `network.direct.tls_key` (for example files you
made with `tailscale cert`). The listener then also accepts TLS on the same port and adds a
`wss://` route for the MagicDNS name (the certificate names it); IP routes stay `ws://`. The
apps do not need it (the session is end-to-end encrypted either way); browsers on an `https:`
page do, and it hides the connection request described in section 5.

## 3. Pair your iPhone

1. On the computer: **Settings → Devices → Pair a device**. The QR lists the routes it carries.
   If they are all "this machine" (loopback), the page says a phone could not use them: go back
   to step 2 and turn on Tailscale or LAN.
2. On the iPhone: open tandem → **Join or pair → Scan QR code** (or paste the
   `tandem://pair#…` link). Join shows "Tried in this order:" with the same routes.
3. The first LAN connection makes iOS ask to "find and connect to devices on your local
   network". Allow it. (If you denied it: iOS Settings → Privacy & Security → Local Network →
   tandem. Tailscale routes work without it.)
4. The phone shows a 6-character code. Type it on the computer when it asks. Done: the phone is
   one of your devices and reconnects by itself from then on.

The pairing link expires after 10 minutes and works once.

## 4. Routes on the phone

- **Which route is in use**: the thread list shows "via …" under each environment, and
  **Settings → Environments** shows it per environment.
- **Switching networks**: when the phone's network changes (Wi-Fi off, Tailscale on, a new
  Wi-Fi) it reconnects within a few seconds on the best route that answers, and while on a
  lower route it checks the better ones every 30 seconds. Messages you send while it is
  switching wait in the outbox and are delivered exactly once.
- **New addresses**: when the computer's addresses change, the daemon tells connected devices
  its new routes, so they keep working as long as one old route answers once.
- **Add route**: Settings → Environments → **Routes** on an environment lets you add a
  `ws://host:port` (or `wss://`) the daemon did not advertise, for example a port forward you set
  up, move routes up and down, test them, or go back to the default order. These choices stay
  on this device and are never sent to the daemon.
- **Notifications**: without a relay the **phone gets no notifications** (push goes through
  the relay, and the iPhone app cannot notify on its own). Open the app to see what changed.
  The desktop app and browsers still notify while they are open.

## 5. Security: what someone on your network can and cannot do

Network access exposes one port on the addresses you chose. Assume anyone on that LAN or tailnet
can reach it.

**They cannot**

- **Read anything or act as you.** Every connection must complete a Noise_IKpsk2 handshake
  (X25519, ChaChaPoly, BLAKE2s) with the daemon's key, which your devices pinned at pairing, and
  a secret from a pairing link, an invite, or an enrolled device key. Without one of those, the
  handshake fails and nothing past it is ever sent. There is no plaintext mode and no password
  to guess.
- **Learn what you run or read your session.** Before the handshake the port says nothing to a
  prober: a wrong path or daemon id gets a bare 404, and an unknown or used-up secret runs the
  handshake against a decoy, so it looks exactly like a wrong guess.
- **Burn your pairing or invite links by guessing.** A wrong secret never consumes a use.
- **Pair a device with a stolen pairing link alone.** A new owner device needs the 6-character
  code typed on a device you already trust, and the link dies after 10 minutes or one use.
- **Impersonate your daemon to your phone.** Routes are only hints; a fake address that answers
  still has to prove the pinned daemon key, so the phone refuses it and tries the next route.
- **Tamper with or replay traffic.** The session is authenticated encryption end to end; a
  modified or replayed message ends the session.

**They can**

- See that a port is open on that address, and the timing and size of encrypted traffic (when you
  are active, roughly how much is streamed).
- **See the connection request on plain `ws://` routes.** Before the encrypted handshake the
  phone sends one cleartext message with the daemon's id and its access grant (whether it is a
  pairing, invite or device grant, the device or invite id, and when it expires). Someone who
  watches the network, or any host answering at a route address on the phone's current network,
  can read it and use it to *start* handshakes, but never to finish one without the secret.
  TLS (section 2) hides it.
- Slow you down or cut you off: flood the port or block it. Limits per source (an IPv6 host
  counts by its /64; every process on the daemon's own machine shares one allowance), a cap on
  unauthenticated sockets where a newcomer pushes out the busiest source's oldest one, a
  3-second deadline to the connection request and a 10-second deadline to the first encrypted
  message, and a message size cap make it expensive, and the phone falls back to another route,
  but someone who controls the network can always deny service.
- Use an **invite link** someone forwarded to them, within the invite's limits (role, uses,
  expiry). Invites default to viewer, one use, 24 hours, with knock on, so you approve who gets
  in; revoke invites you no longer need in Settings.

**Good practice**

- Prefer Tailscale over LAN on networks you do not control (offices, cafés, hotels).
- Turn on only the interfaces you need; keep "Other addresses" empty unless you know why.
- Remove devices you no longer use (Settings → Devices); their keys stop working immediately.
- Treat pairing QRs and invite links like a password while they are valid: they are the secret.
