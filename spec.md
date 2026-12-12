# Đặc tả kỹ thuật (Spec): Xây dựng lại dự án GRA (Instagram → Telegram)

**Ngày cập nhật:** 12/12/2026  
**Phiên bản Spec:** 1.0  
**Mục tiêu:** Xây dựng lại hệ thống theo dõi tài khoản Instagram công khai và gửi thông báo qua Telegram bằng cách giữ nguyên lõi **GRA (Rust)** và thay thế lớp gọi API Instagram đã hỏng bằng **Sidecar Python Playwright**.

---

## 1. Bối cảnh & Mục tiêu dự án

### 1.1. Yêu cầu nghiệp vụ
- Theo dõi **10–30 tài khoản Instagram công khai**.
- Phát hiện và gửi thông báo khi có **Posts (ảnh/carousel), Videos/Reels, và Stories** mới.
- Chu kỳ kiểm tra định kỳ: **12 giờ/lần** (`43200` giây).
- Vận hành **miễn phí**, chạy trực tiếp trên **Windows** (không phụ thuộc Docker, không dùng dịch vụ API trả phí).
- Kênh nhận thông báo: **Telegram Bot** (`@KzexalBot`).

### 1.2. Vấn đề của bản gốc & Quyết định kiến trúc
- Thư viện `instagram = "0.2.3"` trong repo gốc `maxylev/gra` gọi các endpoint `/api/v1/users/web_profile_info/` và `/api/v1/feed/user/...` hiện đều trả về `HTTP 404`.
- **Giải pháp thay thế:** Không tự dò và gắn cứng GraphQL `doc_id` vào Rust (dễ hỏng khi Meta thay đổi frontend). Thay vào đó, tách lớp thu thập dữ liệu ra thành một tiến trình ngoài dùng **Python + Playwright (Chromium)** để bắt gói tin JSON thực tế khi tải trang.
- **Lợi ích khi xây lại từ repo sạch:** Không cần viết lại các bản vá nhập tay `User ID` trong `src/db.rs` và `src/bot/*`. Script Playwright lấy được cả Profile và Posts trực tiếp từ `username`, giữ nguyên luồng sử dụng gốc của GRA.

---

## 2. Kiến trúc hệ thống & Cấu trúc thư mục

> **Lưu ý:** Ký hiệu `<ROOT_DIR>` đại diện cho thư mục gốc dự án trên máy của bạn (ví dụ: `D:\Igmonitor`).

```text
<ROOT_DIR>/
├── config/
│   └── gra.toml                # Cấu hình GRA (giữ nguyên token, db_path, allowed_user_ids)
├── data/
│   └── gra.db                  # Cơ sở dữ liệu SQLite (tái sử dụng nếu còn)
├── gra/                        # Mã nguồn clone sạch từ maxylev/gra (chỉ sửa src/ig.rs)
├── fetcher/                    # Module thu thập dữ liệu mới (Python Playwright)
│   ├── .venv/                  # Môi trường ảo Python
│   ├── browser_profile/        # Hồ sơ Chromium lưu phiên đăng nhập (BẢO MẬT - KHÔNG CHIA SẺ)
│   └── fetch.py                # Script CLI xuất dữ liệu JSON qua stdout
├── tmp/                        # Thư mục tạm lưu media tải về (tự dọn dẹp sau khi gửi)
└── run-gra.ps1                 # Script khởi chạy hệ thống trên Windows
```

### Luồng hoạt động mỗi chu kỳ (12 giờ)
1. `src/poller.rs` (GRA) lấy danh sách tài khoản cần kiểm tra từ SQLite.
2. `src/ig.rs` (GRA) gọi tiến trình ngoài qua `tokio::process::Command`:
   ```text
   <ROOT_DIR>/fetcher/.venv/Scripts/python.exe <ROOT_DIR>/fetcher/fetch.py --username <username> --limit <want>
   ```
3. `fetch.py` mở Chromium ở chế độ ngầm (`headless=True`) với `browser_profile` đã đăng nhập, truy cập trang cá nhân và bắt trực tiếp phản hồi JSON từ mạng (Network Interception).
4. `fetch.py` chuẩn hóa dữ liệu và in **một chuỗi JSON duy nhất** ra `stdout`.
5. `src/ig.rs` phân tích JSON bằng `serde_json`, chuyển thành struct `Profile` / `MediaItem` của GRA.
6. GRA thực hiện so sánh với SQLite và gửi bài mới qua Telegram Bot như thiết kế gốc.

---

## 3. Quy chuẩn giao tiếp dữ liệu (JSON Contract)

Mọi lệnh truy vấn từ `fetch.py` bắt buộc trả về JSON hợp lệ theo định dạng UTF-8 trên `stdout` (mọi log gỡ lỗi phải ghi ra `stderr`).

### 3.1. Trường hợp thành công (`status: "ok"`)
```json
{
  "status": "ok",
  "profile": {
    "id": "51469374998",
    "username": "yenmachboduong",
    "full_name": "10 Kg",
    "is_private": false,
    "followers": 239,
    "following": 159
  },
  "posts": [
    {
      "id": "345678901234567890",
      "shortcode": "ABC123xyz",
      "is_video": false,
      "caption": "Nội dung bài viết...",
      "timestamp": 1765500000,
      "permalink": "https://www.instagram.com/p/ABC123xyz/",
      "media_urls": [
        "https://..."
      ],
      "local_files": []
    }
  ],
  "stories": [],
  "warning": null
}
```

### 3.2. Trường hợp hết phiên đăng nhập (`status: "session_expired"`)
```json
{
  "status": "session_expired",
  "username": "yenmachboduong",
  "message": "Redirected to login or challenge page"
}
```

### 3.3. Trường hợp lỗi khác (`status: "error"`)
```json
{
  "status": "error",
  "username": "yenmachboduong",
  "message": "Mô tả chi tiết lỗi"
}
```

---

## 4. Yêu cầu cấu hình (`gra.toml`)

Cập nhật các thông số sau trong `<ROOT_DIR>/config/gra.toml` để tương thích với trình duyệt Chromium:

- `max_concurrent_checks = 1` *(Bắt buộc: tránh xung đột khóa thư mục `browser_profile` khi nhiều luồng chạy cùng lúc).*
- `http_timeout_secs = 120` *(Đủ thời gian cho trình duyệt khởi động và tải trang).*
- Giữ nguyên: `bot_token`, `db_path`, `allowed_user_ids`, `default_interval_secs = 43200`, `max_send_per_check = 5`.

---

## 5. Lộ trình triển khai & Tiêu chí nghiệm thu

### Giai đoạn 1: Khởi tạo lại nền tảng GRA
- [ ] Kiểm tra và giữ lại `gra.toml`, `gra.db` (nếu còn), `run-gra.ps1`.
- [ ] Clone sạch mã nguồn `https://github.com/maxylev/gra.git` vào `<ROOT_DIR>/gra`.
- [ ] Chạy `cargo check` để xác nhận môi trường biên dịch Rust/MSVC/CMake hoạt động bình thường.
- [ ] Cập nhật `max_concurrent_checks = 1` và `http_timeout_secs = 120` trong `gra.toml`.
- **Nghiệm thu:** `cargo check` không có lỗi.

### Giai đoạn 2: Xây dựng bộ thu thập Playwright độc lập (`fetcher`)
- [ ] Cài đặt Python 3.11+, tạo môi trường ảo `.venv`, cài `playwright` và chạy `playwright install chromium`.
- [ ] Viết `fetch.py` hỗ trợ chế độ `--login` (mở trình duyệt `headless=False` lưu phiên vào `browser_profile`).
- [ ] Đăng nhập 1 lần bằng **tài khoản Instagram phụ** qua lệnh `--login`.
- [ ] Viết logic Network Interception (`page.on("response")`) bắt JSON từ `/graphql` hoặc `/api/v1/` để trích xuất `profile` và `posts`.
- [ ] Chạy thử độc lập với tài khoản `yenmachboduong`.
- **Nghiệm thu:** Chạy lệnh CLI trả về JSON có `"status": "ok"`, đầy đủ thông tin `profile` và danh sách `posts` khớp với thực tế trên web.

### Giai đoạn 3: Tích hợp vào GRA (`src/ig.rs`)
- [ ] Đọc `Cargo.toml` và `src/ig.rs` của repo gốc để xác định chính xác tên struct và kiểu trả về.
- [ ] Thay thế lời gọi crate `instagram` trong hàm lấy Profile và hàm `recent_posts()` bằng lời gọi `tokio::process::Command` tới `fetch.py`.
- [ ] Ánh xạ JSON trả về vào các kiểu dữ liệu gốc của GRA.
- [ ] Tạm thời để `active_stories()` trả về danh sách rỗng `Ok(vec![])` để kiểm thử luồng Posts trước.
- [ ] Biên dịch bản Release (`cargo build --release`).
- **Nghiệm thu:** Chạy `run-gra.ps1`, log không còn lỗi `HTTP 404`, bot `@KzexalBot` gửi thành công bài viết mới về Telegram và cho phép thêm tài khoản mới chỉ bằng `username`.

### Giai đoạn 4: Xử lý Media & Tích hợp Stories
- [ ] Kiểm tra xem link ảnh/video CDN từ Instagram có bị hết hạn hoặc chặn khi Telegram tải trực tiếp không. Nếu có, bổ sung cơ chế tải tệp tạm về `<ROOT_DIR>/tmp` bằng phiên mạng của Playwright và dọn dẹp sau khi gửi.
- [ ] Mở rộng `fetch.py` để kiểm tra và bắt gói tin JSON của Stories.
- [ ] Cô lập lỗi Stories: nếu lấy Stories thất bại, vẫn trả về `posts` bình thường kèm trường `warning`.
- [ ] Nối dữ liệu `stories` vào `active_stories()` trong `src/ig.rs`.
- **Nghiệm thu:** Kiểm thử thành công trên cả tài khoản có Story và tài khoản không có Story mà không làm gián đoạn luồng Posts.

### Giai đoạn 5: Tối ưu vận hành cho 10–30 tài khoản
- [ ] Thêm độ trễ ngẫu nhiên (10–25 giây) giữa các lần kiểm tra tài khoản để tránh bị giới hạn tốc độ.
- [ ] Bổ sung cơ chế cảnh báo qua Telegram khi `fetch.py` trả về `"status": "session_expired"`.
- [ ] Kiểm thử mở rộng theo bậc: 5 tài khoản (24 giờ) → 15 tài khoản → 30 tài khoản.
- **Nghiệm thu:** Hệ thống chạy ổn định liên tục 3 chu kỳ (36 giờ), không rò rỉ dung lượng thư mục `tmp`, không bị khóa phiên.

---

## 6. Nguyên tắc bảo mật & Vận hành

1. **Tài khoản phụ:** Tuyệt đối không dùng tài khoản Instagram chính để đăng nhập vào `browser_profile`.
2. **Bảo mật thông tin nhạy cảm:** Không đưa `bot_token`, `gra.toml`, `gra.db`, hay thư mục `browser_profile/` lên Git, ảnh chụp màn hình hoặc chia sẻ ra ngoài.
3. **Không sửa lan man:** Giữ nguyên hoàn toàn logic Bot, SQLite và Scheduler của GRA trừ khi có lỗi phát sinh thực tế.