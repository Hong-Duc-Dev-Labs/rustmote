# Đặc tả Title bar / Header — Rustmote (nsh)

Trạng thái: đề xuất để implement · Phạm vi: `crates/rustmote-ui-nsh/src/lib.rs` → `fn header()` (khoảng dòng 590–740) và header của cửa sổ 1-monitor (`fn MonitorWindowRoot`, quanh dòng 400).
Tài liệu này chỉ nói **vẽ gì, số bao nhiêu**; không đổi luồng dữ liệu, không đổi `AppSnapshot`.

---

## 1. Mục tiêu thị giác

Header là một dải graphite **phẳng, sáng hơn nền sân khấu đúng một bậc**, với một điểm nhấn xanh `COMMIT` duy nhất ở logo mark; phần còn lại là chữ và những viên thuốc mảnh, để người dùng trả lời được ba câu trong dưới một giây: *máy này là ai* (brand) · *ID để đọc cho người khác là gì* (context) · *máy này đang chia sẻ hay không* (status).

### Điều KHÔNG làm

- **Không tự vẽ nút thu nhỏ / phóng to / đóng, không làm custom window chrome, không bỏ `WS_CAPTION`.** Giữ nguyên title bar OS (Windows 11). Header này là **hàng nội dung nằm dưới** caption OS, không phải caption.
- Không dùng vùng header để kéo cửa sổ (`drag-region`); nếu cần kéo, đó là việc của caption OS.
- Không gradient nhiều màu, không bóng đổ (`elevation` tối đa 1: hairline + bề mặt).
- Không thêm icon khác bộ. Toàn bộ icon lấy từ `kubai_icons_nsh::line`, cùng `stroke_width` quy đổi (mục 8).
- Không dùng màu nhấn cho trạng thái lỗi/offline; không đổi màu theo theme khi chưa chốt theme thứ hai.
- Không để chữ nào dưới **10.5pt**, không dùng weight mono 500 (font mono chỉ nhúng Regular/SemiBold — xem 4.3).

---

## 2. Bố cục header

### 2.1 Số liệu khung

| Thuộc tính | Giá trị | Ghi chú |
|---|---|---|
| Chiều cao | **52pt** | đổi `input_capture::HEADER_LOGICAL_HEIGHT: 44.0 → 52.0` (một chỗ, đã dùng cho cả layout và map con trỏ) |
| Padding trái / phải | **16 / 16** | không cần chừa chỗ cho window controls (đã có caption OS) |
| Padding dọc | 0 (căn giữa) | tâm dọc ở y = 26 |
| Nền | `HEADER_BG` 0x101114 | xem 5.2 |
| Hairline đáy | 1pt `EDGE_RGBA` 0xFFFFFF14 | giữ nguyên như hiện tại |
| Sheen mép trên (mức B/C) | 1pt `HEADER_SHEEN_RGBA` 0xFFFFFF0A | dùng `inset_ring(1.0)` |
| Khoảng cách giữa 3 vùng | 14pt + vạch 1×20 + 14pt | vạch: `EDGE_RGBA`, ẩn khi cửa sổ < 1120pt |
| Tổng chiều rộng tham chiếu | 1456pt | sidebar 360pt bên dưới, không ảnh hưởng header |

### 2.2 Ba vùng

| Vùng | Co giãn | Nội dung (thứ tự trái → phải) |
|---|---|---|
| **Brand** | `flex_none` | logo mark 28×28 → 10 → wordmark "Rustmote" → 8 → chip `REMOTE DESKTOP` |
| **Context** | `flex_1`, `min_w 0` | chip `ID <endpoint>` + nút copy → (tuỳ chọn) `2 MON` · `LAN` |
| **Status** | `flex_none` | (tuỳ chọn) `2 VIEWERS` → pill `Host online/offline` → 2 nút icon 30×30 |

Quy tắc chống xô dịch (DESIGN.md §5.2): pill Host có **`min-width: 104`** để "Host online" và "Host offline" không làm nhảy vị trí các nút bên phải; chip ID có **`min-width: 208`**, `max-width: 232`.
Chip ID **không** được nằm ở vùng phải nữa (khác bản hiện tại): nó là *bối cảnh phiên*, không phải *trạng thái*, và ở mép phải nó cạnh tranh chỗ với pill Host.

### 2.3 Wireframe (1456pt)

```
 16            10        8               14  1  14
 ├─┐          ┌──────────────────┐      ┌┐        ┌───────────────────┐
 │ │  Rustmote │(REMOTE DESKTOP) │      ││        │ ID f5996a00…19a454 ⧉│  2 MON · LAN      ● Host online    ⚙   ▤
 └─┘          └──────────────────┘      └┘        └───────────────────┘   ↑ mono 11 MUTE     ↑ h26 r999      ↑30×30
 28×28         15/600                  20            h26 r8                                     │
                                                                                                  └─ gap 8 ─┘
 26 ── tâm dọc ──────────────────────────────────────────────────────────────────────────────────────────
```

ASCII gọn (đúng tỉ lệ):

```
┌────────────────────────────────────────────────────────────────────────────────────────────┐
│ ▣ Rustmote (REMOTE DESKTOP) │ ID f5996a00…19a454 ⧉   2 MON · LAN   ● Host online   ⚙  ▤ │
└────────────────────────────────────────────────────────────────────────────────────────────┘
```

### 2.4 Căn hàng

- Tất cả `items_center` theo **tâm hình học**, không theo baseline chữ.
- Chữ một dòng đặt `line_height = 1.0` để cap-height nằm giữa hộp; nếu wordmark 15pt vẫn lệch xuống so với chip 11pt, đẩy `padding_top: 0.5–1pt` **chỉ trên wordmark** (không đổi chiều cao vùng).
- Không dùng `justify_between` thuần nữa (nó đẩy 3 vùng ra xa nhau khi cửa sổ rộng); vùng Context dùng `flex_1` để hút khoảng trống.

---

## 3. Logo mark

| Thuộc tính | Giá trị |
|---|---|
| Hộp | **28×28pt**, bo **8pt** (`R_TILE`) |
| Nền | gradient dọc `TILE` 0x1C1C1E → 0x18181A (`.bg_linear_to_b()`), phẳng cũng chấp nhận được |
| Viền | 1pt `HEADER_RING_RGBA` 0xFFFFFF2E (+ `inset_ring`) |
| Icon | `kubai_icons_nsh::line::desktop()` — **size 16.0, stroke_width 2.0** |
| Màu icon | `COMMIT` 0x32C879 (`color(rgb(ui::COMMIT))`) — điểm nhấn duy nhất của header |
| Điểm báo hiệu (tuỳ chọn, mức B/C) | dot 6pt `COMMIT` ở góc dưới-phải, viền 1.5pt `HEADER_BG`, chỉ hiện khi `hosting == true`; khi offline đổi sang `MUTE`. Đây là bản thay thế đúng nghĩa của "chấm xanh 6pt" hiện tại: **trạng thái thuộc về Status, không thuộc về logo** — nếu đã có pill Host thì bỏ dot này (mức A/B bỏ, mức C giữ) |

Lý do dùng `desktop()`: app là remote desktop, glyph màn hình đọc được ngay ở 16pt và khớp với icon `monitor` dùng cho tính năng chọn màn hình (một bộ, một nghĩa — DESIGN.md §4.4).
Không dùng ảnh/SVG logo riêng ở mức A/B: mark vector vẽ bằng icon set luôn sắc ở 100/125/150/200% DPI, không cần asset @2x.

---

## 4. Typography

Font đã nhúng: **Geist** (400/500/600/700) và **Geist Mono** (400/600) — `crates/rustmote-ui-nsh/src/fonts.rs`.

| Phần tử | Family | Size | Weight | Letter-spacing | Màu |
|---|---|---|---|---|---|
| Wordmark "Rustmote" | Geist Sans | **15** | **600** | **−0.2** | `INK` |
| Chip `REMOTE DESKTOP` | Geist Mono | **10.5** | **600** | **+0.55** (≈0.05em); chuỗi đã viết hoa sẵn, không dùng text-transform | `MUTE` |
| Nhãn `ID` / `MON` / `LAN` | Geist Mono | **10.5** | 600 | +0.55 | `MUTE` |
| Giá trị endpoint | Geist Mono | **11.5** | 400 | 0 | `INK`, `tabular_nums()` |
| Pill `Host online/offline` | Geist Sans | **11.5** | **600** | 0 | `GOOD` / `MUTE` |
| Bộ đếm `2 VIEWERS` | Geist Mono | 11 | 400 | +0.3 | `MUTE`, `tabular_nums()` |

Ghi chú:
- 4.3 — mono chỉ có 400/600; **không** đặt mono 500 (sẽ rơi về weight khác hoặc tổng hợp giả).
- Thang chữ dùng đúng 3 cỡ (10.5 / 11.5 / 15) — đủ 2 cấp thứ bậc trong mỗi cụm (wordmark đậm + chip mờ).
- Tuyệt đối không wrap trong header: mọi nhãn `white_space: nowrap`; phần co được là **độ dài endpoint** (mục 7), không phải nhãn.

---

## 5. Màu

### 5.1 Map sang token hiện có (`mod ui`)

| Vùng | Token | Hex |
|---|---|---|
| Nền header | **`HEADER_BG` (mới)** | 0x101114 |
| Hairline đáy header | `EDGE_RGBA` | 0xFFFFFF14 |
| Viền chip / nút icon | **`HEADER_RING_RGBA` (mới)** | 0xFFFFFF2E |
| Nền chip ID | `TILE` | 0x1C1C1E |
| Wordmark, giá trị endpoint | `INK` | 0xF5F5F6 |
| Chip caps, nhãn, icon chưa hover | `MUTE` | 0x9B9BA1 |
| Icon hover / focus ring nút | `CTL` → `CTL_HOVER`, `FOCUS` | 0x2B2B2E → 0x38383C, 0x378EF0 |
| Icon nhấn (logo mark) | `COMMIT` | 0x32C879 |
| Pill Host online | `GOOD_SOFT` + `GOOD` | 0x132A1E + 0x3FBF73 |
| Pill Host offline | `TILE` + `MUTE` | 0x1C1C1E + 0x9B9BA1 |
| Lỗi / đang ghi (nếu có) | `BAD` | 0xFF7378 |
| Cảnh báo (VD: relay thay vì LAN) | `WARN` | 0xF0A52E |

### 5.2 Token mới đề xuất (thêm vào `mod ui`, không đổi token cũ)

| Token | Hex | Lý do |
|---|---|---|
| `HEADER_BG` | `0x101114` | Nằm giữa `FRAME` (0x0D0D0E, nền sidebar) và `STAGE` (0x16171B). Header đọc là **một dải** khác sidebar mà không phải tăng viền; các chip `TILE` đặt trên đó vẫn nổi (TILE ≫ HEADER_BG: 1.11 → nhờ viền mới đọc được, xem dưới). |
| `HEADER_RING_RGBA` | `0xFFFFFF2E` | Trắng 18% chồng `HEADER_BG` = ~#3B3C3E, tương phản **1.71:1** — ngưỡng nhìn thấy được của hairline trên nền tối; `EDGE_HI_RGBA` (14%) chỉ đạt **1.47:1**, quá mờ khi header không còn viền dày. Chỉ dùng cho chip/nút trong header, **không** thay `EDGE_RGBA` toàn app. |
| `HEADER_SHEEN_RGBA` | `0xFFFFFF0A` | 1pt sáng ở mép trên cùng: mô phỏng ánh sáng mép của một dải kim loại (mhk dùng đúng thủ pháp `inset 0 0 0 1px` + watermark). Không dùng bóng đổ. |
| `HEADER_GLOW_RGBA` | `0x32C87912` | **Chỉ mức C.** Quầng radial `COMMIT` 7% phủ `HEADER_BG` → ~#121E1B, tương phản 1.1:1 với nền header: không đọc thành màu, chỉ thành "ấm". Cấm dùng >8% vì nó ăn vào vùng đen của viewport ngay dưới, làm sai cảm nhận độ sáng ảnh remote. |

### 5.3 Cặp tương phản phải kiểm (đã tính)

| Cặp | Tỉ lệ | Đạt |
|---|---|---|
| `INK` 0xF5F5F6 trên `HEADER_BG` | **17.3** | AAA |
| `MUTE` 0x9B9BA1 trên `HEADER_BG` | **6.8** | AA+ (chữ 10.5pt) |
| `MUTE` 0x9B9BA1 trên `TILE` (chip ID) | **6.2** | AA+ |
| `INK` trên `TILE` (giá trị endpoint) | **15.6** | AAA |
| `GOOD` 0x3FBF73 trên `GOOD_SOFT` 0x132A1E | **6.5** | AA+ |
| `COMMIT` 0x32C879 trên `HEADER_BG` | **8.7** | AAA (icon mark) |
| `HEADER_RING` (white 18%) trên `HEADER_BG` | 1.7 | ≥1.5 cho hairline |
| `GOOD_SOFT` trên `HEADER_BG` (bề mặt pill) | 1.24 | Chỉ đạt **khi có viền** 0x3FBF7355 — bắt buộc giữ viền |

Trạng thái không được chỉ dựa vào màu: pill Host luôn có **chữ**, và dot/icon khác hình giữa online (dot đặc `GOOD`) và offline (vòng `MUTE`).

---

## 6. Chip trạng thái Host

| Thuộc tính | Online | Offline |
|---|---|---|
| Dạng | pill `rounded_full`, h **26pt**, `px 10`, `gap 6` | như trái |
| Nền | `GOOD_SOFT` 0x132A1E | `TILE` 0x1C1C1E (**không** dùng `CTL` 0x2B2B2E — quá to tiếng cho trạng thái thụ động) |
| Viền | 1pt 0x3FBF7355 | 1pt `EDGE_RGBA` |
| Icon | `line::dot()` size 12, stroke 2.4 — hoặc giữ `view` 8pt `rounded_full` như hiện tại nếu muốn khớp tuyệt đối | `line::circle_dot()` size 12, màu `MUTE` |
| Chữ | `Host online`, Geist Sans 11.5/600, `GOOD` | `Host offline`, 11.5/600, `MUTE` |
| `min_width` | 104 | 104 |
| Hover | chỉ đổi `bg` +2% (không có hành động mặc định) | như trái |

`circle_dot` (vòng có chấm) cho offline thay vì `dot` đặc màu xám: offline là *trạng thái rỗng*, không phải *trạng thái xám* — phân biệt được cả khi in xám.

---

## 7. Chip ID thiết bị (vùng Context)

| Thuộc tính | Giá trị |
|---|---|
| Dạng | hộp bo **8pt** (`R_TILE`) — *cố ý khác* pill trạng thái bo 999: hộp = dữ liệu, pill = trạng thái |
| Kích thước | h **26pt**, `px 8`, `gap 6`, `min_w 208`, `max_w 232` |
| Nền / viền | `TILE` + 1pt `HEADER_RING_RGBA` |
| Nhãn | `ID` — Geist Mono 10.5/600/+0.55, `MUTE` |
| Giá trị | endpoint rút gọn, Geist Mono 11.5/400, `tabular_nums`, `INK` |
| Độ dài hiển thị | **8 ký tự + `…` + 6 ký tự cuối** (giữ `short_endpoint()` hiện có: `f5996a00…19a454` = 17 glyph). Endpoint ngắn ≤ 18 ký tự hiển thị nguyên. Không bao giờ xuống dòng; cắt trước khi tràn |
| Nút copy | `line::copy()` size **14**, stroke 2.0, mặc định `MUTE`; hit area 22×22, bo 5pt |
| Hover (nút copy) | nền `CTL`, icon → `INK`; `transition 150ms cubic-bezier(.2,.8,.2,1)` |
| Sau khi copy | icon đổi `line::check()` size 14 màu `GOOD` trong **1200ms**, tooltip "Đã copy ID"; hover vào cả hộp ID cũng đổi con trỏ `pointer` và nền `TILE → 0x212124` |
| Bàn phím | cả hộp ID là một focus target: `FOCUS` 2pt, offset 2; `Enter` = copy |
| A11y | `label: "Copy device ID f5996a00…19a454"` (icon đứng một mình phải có nhãn — DESIGN.md §4.4) |

Vị trí trong vùng Context: `[chip ID]` → `12` → `2 MON` → `6` → `·` → `6` → `LAN` (mono 11, `MUTE`; chữ `RELAY` dùng `WARN`). Các mục sau dấu `·` là **tuỳ chọn**: ẩn trước khi hẹp, chip ID không bị đẩy.

---

## 8. Mapping icon Kubai (`kubai_icons_nsh::line`)

API: `line_icon().icon(line::xxx()).size(18.0).stroke_width(1.75).color(...)`.
`color` để trống ⇒ icon ăn màu chữ xung quanh (mặc định nên để trống).
`stroke_width` quy đổi: **`stroke_width = 31.2 / size`** (để nét hiển thị ≈ 1.3pt, khớp nét SVG 1.75/24 của mhk).

| Hành động | Hàm icon | Size | Stroke | Ghi chú |
|---|---|---|---|---|
| Pairing (mở/đóng panel ghép nối) | `link` | 16 | 2.0 | cặp đôi với `unlink` |
| Ghép nối bằng QR | `scan_eye` | 16 | 2.0 | không có icon `qr` trong bộ |
| Ghép nối bằng PIN | `keyboard` | 16 | 2.0 | PIN nhập bằng bàn phím |
| Connect (tới peer đã ghép) | `plug` | 16 | 2.0 | nối transport, khác `link` (khái niệm) |
| Disconnect | `unplug` | 16 | 2.0 | |
| Kết thúc phiên đang xem | `phone_hang_up` | 16 | 2.0 | dùng trong drawer/overlay, không đặt ở header |
| Revoke thiết bị (ACL) | `user_x` | 16 | 2.0 | "xoá quyền của một người", không dùng `trash` |
| Send file | `send` | 16 | 2.0 | nút `Send file…` |
| Download (nhận) | `download` | 16 | 2.0 | |
| Upload (gửi) | `upload` | 16 | 2.0 | |
| Transfer đang chạy | `hard_drive_upload` | 16 | 2.0 | kèm % mono tabular |
| Mic bật / tắt | `mic` / `mic_off` | 16 | 2.0 | |
| Speaker bật / tắt | `volume_2` / `volume_x` | 16 | 2.0 | |
| Monitor (chọn màn hình) | `monitor` | 16 | 2.0 | | 
| Monitor không khả dụng | `monitor_off` | 16 | 2.0 | |
| Extended display (SudoVDA) | `monitor_smartphone` | 16 | 2.0 | "màn hình phụ" |
| Settings | `settings` | **18** | 1.75 | nút icon trong header |
| Copy | `copy` | 14 | 2.0 | trong chip ID (§7) |
| Copy xong | `check` | 14 | 2.0 | 1200ms |
| HUD (telemetry) | `chart_line_dots` | **18** | 1.75 | HUD là số liệu, không phải terminal |
| Mouse capture đang giữ | `mouse` | 16 | 2.0 | kèm badge trạng thái qua `hover` |
| Mouse capture nhả | `cursor_arrow` | 16 | 2.0 | |
| Nhấp chuột remote | `mouse_pointer_click` | 16 | 2.0 | dùng trong HUD/overlay |
| Files (thư mục nhận) | `folder` | 16 | 2.0 | |
| Unattended (không cần xác nhận) | `shield_keyhole` | 16 | 2.0 | |
| Bắt buộc xác nhận | `lock_keyhole` | 16 | 2.0 | |
| Clipboard sync | `clipboard_copy` | 16 | 2.0 | |
| Refresh danh sách | `rotate_cw` | 16 | 2.0 | **không có `refresh()` trong 0.38** — `rotate_cw` = tải lại, `sync` = đồng bộ trạng thái, `rotate_ccw` = huỷ/undo |
| Đóng panel / hộp thoại | `x` | 14 | 2.2 | hit area ≥ 28×28 |
| Start Host | `power` | 16 | 2.0 | |
| Stop Host | `stop` | 16 | 2.0 | màu `BAD` |
| LAN only | `wifi` / `network` | 14 | 2.0 | vùng Context; relay dùng `network` + `WARN` |
| Đang ghi / live | `record` | 12 | 2.4 | chỉ khi thực sự có recording |
| Lỗi | `circle_alert` | 16 | 2.0 | luôn kèm chữ |

Quy tắc: icon **đứng một mình** (nút icon) phải size 18 + `label(...)`; icon **trong nút có chữ** size 16, bỏ `label`. Mức B/C bật `hover: Some(true)` cho icon trong nút để Kubai chạy motion, mức A để `false`.

---

## 9. Ba mức biến thể

| Mức | Mô tả một dòng | Khi nào chọn |
|---|---|---|
| **A — Tối giản** | Giữ **44pt**, nền `FRAME`, không sheen không glow, đúng 2 phần tử bên phải (pill Host + 1 nút Settings), ID chip nằm cạnh brand, 0 icon trang trí. | Khi cần ship trong tuần này: rủi ro gần bằng 0, không đụng chiều cao viewport, không thêm token. |
| **B — Cân bằng** ⭐ | **52pt**, `HEADER_BG` + hairline đáy + sheen 1pt, đủ 3 vùng, logo mark 28pt có `desktop()`, chip ID + copy, pill Host, 2 nút icon 30×30, không glow không watermark. | **Khuyến nghị.** |
| **C — Giàu chi tiết** | B + quầng `COMMIT` 7% sau brand + watermark glyph 5% opacity ở giữa (như `tbwm` của mhk) + chip phụ `MON`/`LAN` + nhãn "máy này là host/viewer" + motion Kubai khi hover. | Khi app có màn hình chào/marketing cần ảnh đẹp; không dùng làm mặc định. |

**Khuyến nghị: mức B.** Lý do cụ thể, không phải "vì đẹp vừa":

1. App này có **viewport đen ngay dưới header**. Glow và watermark (mức C) làm mắt thích nghi sai: dải header ấm hơn khiến người dùng đánh giá ảnh remote tối hơn thực tế — đúng loại lỗi mà một công cụ remote desktop không được mắc.
2. Mức A bỏ chip ID khỏi vị trí dễ đọc: đó là thứ người dùng **đọc thành tiếng** cho người ở đầu bên kia; nó phải ở vùng Context giữa, không phải nấp sau brand.
3. 52pt là đủ để logo mark 28pt + chip 26pt có "thở" 13pt trên/dưới, mà vẫn giữ header mỏng hơn sidebar item (36pt) một bậc — header không được dày hơn nội dung.
4. Mức B chỉ thêm 2 token mới thực sự cần (`HEADER_BG`, `HEADER_RING_RGBA`) + 1 tuỳ chọn (`HEADER_SHEEN_RGBA`) ⇒ theme thứ hai (light) sau này chỉ phải map 3 giá trị.

---

## 10. Ghi chú triển khai (nsh)

- Gradient có sẵn: `.bg_linear_to_b()` + `.gradient_from(...)` / `.gradient_to(...)`; `.bg_radial()` (tâm giữa phần tử) cho glow mức C ⇒ đặt trong một `view` con `w(360).h(52).overflow_hidden()` ở mép trái, `pointer_events_none()`.
- Viền trong 1pt trên nền ripple: dùng `.inset_ring(1.0).inset_ring_color(...)` thay cho `border_1` khi phần tử đã có `rounded` và cần viền không chiếm layout.
- Sheen: cần viền **chỉ trên** ⇒ hoặc `inset_ring` 1pt toàn bộ với alpha rất thấp (0x0A, không thấy ở 3 mép kia), hoặc một `view` 1pt `w_full` đặt trên cùng.
- `HEADER_LOGICAL_HEIGHT` là hằng dùng chung cho layout **và** `viewport_rect()` (map con trỏ) — đổi 44→52 là một dòng và tự nhất quán; nhớ chạy lại `docs/manual-qa-checklist.md` mục con trỏ/HUD.
- Kiểm ở 4 mức DPI (100/125/150/200%) và ở cửa sổ hẹp nhất: wordmark và chip `REMOTE DESKTOP` không được cắt; thứ tự mất chỗ khi hẹp: chip phụ `MON`/`LAN` → bộ đếm `VIEWERS` → nút icon thứ 2 → chip `REMOTE DESKTOP` (giữ ID + pill Host + wordmark tới cùng).

---

## 11. Sai lệch đã chốt ở bản cài đặt (commit `0acff65`, `95c7bfe`)

Các điểm dưới đây là quyết định **có chủ đích** khi implement — spec phía trên giữ
nguyên làm lịch sử thiết kế; khi đọc để sửa code, lấy bảng này làm chuẩn:

| Hạng mục | Spec phía trên | Bản cài đặt | Lý do |
|---|---|---|---|
| Chiều cao header | 52pt | **52pt** (đã đổi `HEADER_LOGICAL_HEIGHT`) | khớp spec |
| Nền header chính | `HEADER_BG` | có, nhưng `MonitorWindowRoot` vẫn `FRAME` | màn phụ chỉ stream, không cần phân cấp header |
| Sheen trên | `HEADER_SHEEN_RGBA` | **bỏ** | nsh 0.11 chưa có inset-ring trên mọi nền; hairline đáy đủ phân tách |
| Nút bên phải | Settings + HUD | **HUD (`layout_dashboard`) + Mouse capture (`mouse_pointer_click`)** | app chưa có màn Settings; hai nút này là toggle thật, có label on/off qua `icons::toggle` |
| Chip ID | `min 208 / max 232`, nền `TILE` | `max_w 232`, nền `TILE`, endpoint truncate trước nút copy | co giãn theo cửa sổ, cùng kết quả |
| Nút copy | icon `copy` → `check` 1.2 s | có, thêm token đếm lần bấm để bấm lại không bị timer cũ tắt sớm | tránh race |
| Host offline | chấm đặc 7XT + `circle_dot` | chấm đặc 7pt cho cả hai trạng thái (đổi màu + nền pill) | đủ phân biệt, đỡ thêm icon |
| `CTL_HOVER` | 0x38383C | **0x32323A** | MUTE trên nền hover đạt 4.6:1 (AA) thay vì 4.22:1 |
| `T_MICRO` | cấm < 10.5pt | **10.0** | chip `REMOTE DESKTOP`/`ID`/`VIEWER` là caption mono in hoa, đạt tương phản, giữ đồng nhất token 10/11/12/13 |
| Icon Connect / Send file | `plug` / `send` | `link` / `upload` | có sẵn trong `kubai-icons 0.38`, nét khớp bộ còn lại |
| Focus ring | `inset_ring` | `outline(px(1.0))` | outline không chiếm layout nên không nhảy 2px khi Tab |
