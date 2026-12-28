# Feature comparison — BloodDesk v1.3.0 and Rustmote v1

**Keep Rustmote’s architecture.** BloodDesk’s strongest reusable ideas are bounded session checks, a low-copy Windows fallback and lossless refresh for still content. Its Android app controls a desktop. The reverse direction, Vietnamese composition and an extended Windows desktop remain Rustmote-specific work.

## Source manifest — Dafenxz0/blooddesk

Shallow clone of [main, tag v1.3.0](https://github.com/Dafenxz0/blooddesk/tree/185b02cfec562c76ac91b0e16decbe790088a478), commit `185b02cfec562c76ac91b0e16decbe790088a478`, dated 2026-12-28. Static inspection of tracked files, README, package manifest, Android manifest and WAN launcher. Repomix unavailable, so direct source reads were used. No upstream code, tests, binaries or scripts ran. Temporary clone removed and absence verified. Line references below are pinned to this revision.

[LICENSE](https://github.com/Dafenxz0/blooddesk/blob/185b02cfec562c76ac91b0e16decbe790088a478/LICENSE) is [MIT](https://opensource.org/license/mit), Copyright (c) 2026 Dafenxz0. Preserve copyright and permission notices in copies or substantial portions. Carry the complete license including disclaimer with redistributed code. Check bundled dependencies such as the QR scanner JAR separately. No code copied.

Physical lines including blanks, comments and embedded strings, counted with ReadAllLines on Git-tracked files in the three implementation trees. Excludes manifests, resources, scripts, binary dependencies and promotions.

| Tree | Files | Lines | Share | Excluding tests and bench |
|---|---:|---:|---:|---:|
| src/*.blood | 21 | 8,092 | 40.6% | 6,828 |
| native/*.c | 6 | 4,757 | 23.9% | 4,757 |
| android/src Java | 13 | 7,073 | 35.5% | 6,414 |
| Viewer standalone TS/TSX/HTML | 0 | 0 | 0% | 0 |
| Total | 40 | 19,922 | 100% | 17,999 |

The last column excludes *_tests.blood, bench.blood and BdkSelfTest.java. C and Java together account for 62.1% there. C is native FFI, including the GUI and POSIX backend. Java is an independent wire client. Even the Blood figure includes HTML/CSS/JS in web.blood (1,096 lines including server helpers). All 3 TS, 13 TSX and 11 HTML files belong to promotional projects.

## Local project — Rustmote v1

Baseline is the supplied locked design. The project root contained plans only. No concurrent plan inspected or edited. Rustmote-core owns platform-neutral state, iroh transport and media/input contracts. Native Shell owns presentation with nsh-gpu and IME viability still open. Windows and Android adapters supply capture, input and display services. Latency figures are goals. No local implementation or matched performance results were available.

## Source anatomy

* Desktop entry flows from src/main.blood into src/net.blood. package.blood and src/platform.blood connect the engine to native capture, input, audio, JPEG and H.264. The Win32 GUI adds host configuration. Android paths below are relative to android/src/com/blooddesk/app.
* Host accepts a connection → serves viewer or upgrades WebSocket → checks origin and challenges credentials → rejects or grants control → announces monitor and optional UDP endpoint → processes input, clipboard, files, audio, ACKs and paced capture → timeout/disconnect releases held keys and native resources. The synchronous session loop limits concurrency. See net.blood:486–690, 790–919, 966–1244, 1512. Android has queued writes, a UDP receiver and a separate decoder drain thread (BdkClient.java:136–145, 658–735, RemoteSurfaceView.java:440).
* Configuration includes host port, FPS, PIN, public URL, quality and monitor selection. Server and device lookup are distinct CLI paths. Session state, directory and relay pairing live in memory. Browser assets ship inside the executable. No database migration applies to this comparison.

## Head-to-head

| Aspect | BloodDesk | Rustmote v1 | Recommendation |
|---|---|---|---|
| Fast motion | Windows MF AVC, Android AVC decode | DXGI and hardware codecs on both hosts | Retain hardware path, measure queue age |
| Text and still UI | Lossless tiles or JPEG regions | Hardware video first | Optional crisp refresh after idle |
| Internet | WS/TCP, optional UDP FEC, separate relay | iroh QUIC direct and relay | Keep transport, evaluate parity separately |
| Control | Android or browser → desktop | Windows ↔ Android | Keep Android host and virtual IME |
| Display | Switch one active physical output | Lazy per-monitor sessions, optional IDD | Preserve topology and independent cursor |
| Verification | Bounded state exploration | Rust core contracts | Reuse invariants and independent traces |

### Capture, compression and latency

native/platform_win32.c:261–316, 380–415, 499–503 uses DXGI duplication, checks dirty/move metadata on the RGBA path and has persistent GDI fallback. Native desktop damage and codec tile comparisons are separate. native/h264_win32.c:214–262, 356, 612–784, 877 maps staging BGRA and converts directly into an NV12 MF buffer with low-latency settings. This saves an intermediate RGBA copy but still involves CPU reads and color conversion. Hardware MFT selection depends on the machine. No guaranteed NVENC or HEVC path follows from this code.

net.blood:648–657, 1227–1410 selects HD or reduced-size AVC starting at 8 or 3.5 Mb/s, with ACK feedback, in-flight limits and forced keyframes including a 180-frame threshold. Capture can fall back to RGBA encoding, then JPEG regions if AVC fails. Quality zero uses lossless DeflateRaw. codec.blood:564–700 groups JPEG strips and can collapse widespread changes into a bounding box.

codec.blood:166–224, 262–410 compares clipped 64×64 tiles row by row against retained RGBA, skips unchanged tiles, updates history and emits solid color, compressed bytes or raw when compression loses. Zstd exists in the library. The live lossless path selects raw DEFLATE. Android BdkClient.java:895–985 decodes JPEG or applies solid/raw/Inflater patches with reused buffers. RemoteSurfaceView.java:380–473 decodes AVC via MediaCodec to a TextureView surface. Android never computes host damage here.

At 1920×1080 there are 30×17 tiles. One solid tile costs 14 bytes of metadata plus 4 color bytes and an 8-byte frame header for a single update. A full raw frame is 8,294,400 pixel bytes, about 3.98 Gb/s at 60 Hz before headers. At 8 Mb/s the average AVC budget is about 16.7 KB/frame. These are arithmetic bounds and targets, not measured rates. Sparse edits preserve glyph edges cheaply. Scrolling, camera noise and video can dirty almost everything and consume CPU even before network queuing. Inter-frame AVC/HEVC can exploit motion but chroma subsampling can blur colored text.

At 60 Hz one frame takes 16.7 ms. Two queued frames consume 33.3 ms of a 40 ms LAN target. Compare input-to-photon p50/p95, queue age, bytes and glyph quality under typing, scrolling and motion with matched resolutions and loss. README’s 3440×1440, 240 ms RTT workload cannot establish either Rustmote target. A reliable refresh needs monitor ID, generation and base-frame agreement. Drop stale patches on resize, monitor switch or newer video and request a fresh base on loss.

### Transport, rendezvous and trust

src/proto.blood defines BDK1 framing with a 16-byte header. WS/TCP carries control and fallback video. net.blood:1278–1298, 1532–1614 encrypts AVC for BDU1 UDP, splitting frames into systematic shards with loss-dependent Cauchy Reed–Solomon parity (src/fec.blood, BdkFec.java). Recovery within parity capacity saves a retransmission round trip but costs bandwidth, buffering and CPU. Oversized or unavailable UDP paths can return to WS. TCP loss can delay later input or frames on the same connection.

net.blood:80–302 combines registration, lookup, relay allocation, token pairing and a synchronous bidirectional TCP pump on port 21116. main.blood:93–104 routes connect to probe_peer. This demonstrates directory lookup and a bridge primitive. No integrated automatic host-to-APK NAT punching and relay migration was evident. Tailscale address selection relies on the external overlay. The hbbs/hbbr analogy describes roles, with no demonstrated RustDesk wire compatibility.

blooddesk-wan.ps1:10–32 can download latest cloudflared, starts a Quick Tunnel to loopback HTTP, extracts a public trycloudflare URL and passes it to host. Android’s UDP negotiation explicitly requires !tls (BdkClient.java:549). This route uses WSS through an intermediary and cannot claim direct UDP latency. It also introduces a third-party service and executable dependency.

net.blood:538–553, 600–622, 790–919 and src/crypto.blood/BdkCrypto.java show origin filtering, nonce-based PIN/password proof, reconnect lockout and negotiated X25519/HKDF/AES-GCM with replay handling. The host also accepts AuthOk with flag zero for the non-E2EE branch. Browser TLS depends on deployment and terminates at the tunnel edge there. Avoid assuming universal end-to-end coverage or treating standalone identity/PQC helpers as evidence of live peer authentication. Keep iroh’s secure transport and bind approved device identity, session permissions and revocation to it. Transport security alone cannot authorize input.

### Android direction, Unicode and monitors

android/AndroidManifest.xml declares Internet and camera access. RemoteSurfaceView.java:715 interprets local gestures and MainActivity.java:1828–1830 forwards mouse movement, buttons and wheel. No Android MediaProjection producer, accessibility gesture injector, InputMethodService or ADB control backend was found. PC → Android needs all three planned Android services plus MediaCodec encoding, consent handling and explicit behavior on service loss.

MainActivity.java:1139,1640 passes local text to BdkClient.java:306–328. Each Java UTF-16 unit becomes down/up packets marked 0xFFFF, with Enter special-cased. net.blood:994–1008 routes these to native/platform_win32.c:580–624 via SendInput and KEYEVENTF_UNICODE alongside a separate physical scan-code path. Already composed “Tiếng Việt” can reach compatible Windows controls. Local Gboard commits and raw Telex/VNI keystrokes handled by EVKey/UniKey are different modes. Sending both risks duplicate conversion. No shared composition range, replacement, cancellation or focus protocol was evident. Surrogate pairs span events. Browser keyCode and text-trap behavior (web.blood:1016,1071–1085) adds layout uncertainty.

Keep one composition owner per field. Distinguish physical shortcuts from reliable UTF-8 preedit/commit/edit events. Validate NFC and decomposed accents, backspace during composition, Gboard suggestions, reconnect, focus changes and Windows → Android InputConnection delivery. Compatibility remains untested.

native/platform_win32.c:28–55, 150, 464–503, 558 enumerates monitor rectangles, selects one and maps absolute pointer coordinates across the virtual desktop. net.blood:1045–1065 refreshes dimensions and encoder state on switch. [SetProcessDPIAware](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setprocessdpiaware) gives system DPI awareness. Cursor drawing occurs in captured pixels including NV12 (h264_win32.c:736–777). No independent network cursor plane, concurrent per-output streams or virtual display driver was identified. Keep stable IDs, physical origins including negatives, per-output scale, rotation and topology generations. Lazy capture and IDD must distinguish mirroring from extending the desktop.

### Verification and browser viewer

package.blood imports verify for tests. src/session_tests.blood:23–105 explores hello, challenge, auth, toggles, frame/input including sequence zero, and close. Sequence advancement stops at three. Invariants cover role isolation, bounded failures, lockout and no pre-auth activity. Deadlock checking is disabled. Model and conformance adapter both call SessionState.step. Live handlers also use permission predicates, so this cannot establish network-to-OS enforcement. proto_tests.blood:82 and codec_tests.blood:83 specify 150 framing and 40 bit-exact codec trials. No evidence here proves crypto, FFI safety, NAT success or latency. Test results were not reproduced.

src/web.blood:490–1091 embeds JavaScript, WebSocket, canvas, WebCodecs and fallback decoding. A browser without VideoDecoder requests quality zero. Convenient for temporary viewing, but browser-to-iroh connectivity, origin policy, identity, clipboard/file permissions and IME require independent design. Defer a browser gateway unless zero-install access becomes an explicit requirement.

## Dependency and overlap matrix

EXISTS means covered by the locked design. NEW adds scope. CONFLICT changes a locked contract.

| Source dependency | Local surface | Status | Ownership or cost |
|---|---|---|---|
| DXGI, MF, SendInput | Windows adapter | EXISTS | Platform team owns driver fallback |
| Java decoder and touch UI | Android viewer and nsh | EXISTS | Surface lifecycle and coordinate mapping |
| Deflate tiles and JPEG | Core media and both renderers | NEW | History, synchronization, decoder limits |
| WS, relay, crypto, tunnel | iroh and pairing | CONFLICT | Duplicate services and trust model |
| Java key packets | Virtual IME and shell input | CONFLICT | Composition and focus ownership |
| Single active monitor | Output registry and IDD | CONFLICT | Topology and cursor correctness |
| verify and embedded JS | Local Rust tests and optional gateway | NEW | Separate test oracle and browser maintenance |

## Challenge and decision matrix

| # | Decision | Source way | Local way | Hybrid or simpler choice | Risk if wrong | Choice |
|---|---|---|---|---|---|---|
| 1 | Media | CPU staging plus MF | Hardware surfaces | Keep low-copy fallback only | Excess queue delay and rework | Adapt |
| 2 | Crisp UI | Stateful tiles | Video | Compare idle keyframe first | Stale pixels after loss | Adapt conditionally |
| 3 | WAN | TCP relay plus UDP parity | iroh | Consider bounded parity only on measured loss | Relay and congestion redesign | Skip stack |
| 4 | Trust | Optional application encryption | Authenticated peers | Explicit control grants | Unauthorized control | Skip protocol |
| 5 | Android | Client only | Bidirectional | Retain host services | Missing reverse direction | Skip transplant |
| 6 | Text | UTF-16 key pairs | UTF-8 IME | Keep separate physical mode | Corrupted edits | Adapt distinction |
| 7 | Display | One output | Lazy outputs and IDD | Borrow switch invalidation | Input on wrong monitor | Adapt |
| 8 | Verification | Bounded model | Rust core | Independent expected traces | Shared logic masks errors | Port invariants |
| 9 | Browser | Embedded WS | Native Shell | Defer gateway | Extra exposed control surface | Skip v1 |

## Risk score and recommendation

**High for wholesale adoption, seven critical assumptions** (rows 1–7). Each could compromise security or plausibly require over two days of cross-layer rework. The framework marks five or more high. Rows 8–9 are excluded because isolated local checks and a deferred viewer add no live control path.

**Port** the session invariants as local behavioral expectations, including release of held inputs on disconnect. **Adapt** output-switch invalidation and bounded frame queues. Consider lossless refresh or parity only if measurements beat a simple keyframe or ordinary datagram recovery within the same latency budget. **Skip** the custom server, crypto, launcher, whole Java client and browser gateway for v1.

The coordinator can fold these verification and fallback criteria into the existing design or retain this report as reference with no scope change. No implementation, CI changes or plan edits were made.
