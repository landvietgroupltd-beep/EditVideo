# PAO: dựng hàng loạt video quảng cáo sang thị trường Philippines

Ngày: 2026-12-12 · Trạng thái: bản nháp chờ duyệt

## 1. Mục đích và lý do

Chủ shop có nhiều video quảng cáo sản phẩm đang chạy trên Facebook, bằng ngôn ngữ khác
(ví dụ ba video mẫu "Deep Cleansing Foot Patch" là tiếng Mông Cổ). Họ muốn đưa chúng sang
thị trường Philippines **hàng loạt**. Họ dán link video, chọn ngôn ngữ đầu ra và giọng
nam hoặc nữ, rồi bấm **Start edit**. PAO trả về:

1. video đã thay lời thoại và toàn bộ chữ trên hình sang ngôn ngữ đầu ra, giữ nguyên độ
   dài video;
2. một bài đăng Facebook bán hàng đi kèm.

Họ vẫn có thể mở từng video ra sửa tiếp bằng khung chat Claude như hiện nay. Mục tiêu là
xử lý nhiều video cùng lúc và giảm việc làm tay xuống gần bằng không.

## 2. Mục tiêu, ngoài phạm vi, điều không được xảy ra

**Mục tiêu**
- Nhận một hoặc nhiều link (trước mắt là Facebook, gồm reel, video công khai và video
  riêng tư mà tài khoản người dùng xem được), mỗi link thành một **tab** (một project).
- Mỗi tab có 2 lựa chọn: **ngôn ngữ đầu ra** và **giọng nam/nữ**. Trước mắt chỉ có
  Philippines (nam, nữ); sau này thêm ngôn ngữ khác bằng cấu hình, không phải viết lại.
- Bấm Start edit thì chạy toàn bộ quy trình ngầm. Các tab chạy **song song**, chuyển tab
  không làm dừng tab khác, đóng PAO rồi mở lại vẫn thấy các tab.
- Kết quả: video MP4 1080×1920 cùng độ dài gốc, và file chữ chứa bài đăng.
- Giao diện chỉnh sửa và khung chat Claude giữ nguyên để sửa tiếp.

**Ngoài phạm vi (lần này)**
- Các nền tảng ngoài Facebook (TikTok, YouTube…). Bộ tải phải dễ mở rộng, nhưng chỉ
  Facebook là bắt buộc chạy được.
- Tự đăng bài lên Facebook.
- AI xoá chữ (inpainting). Chữ gốc nằm trong ô nền đặc nên chỉ cần ô mới đè lên.
- Ngôn ngữ đầu ra khác Philippines.

**Không được xảy ra (làm vậy là thất bại dù chạy được)**
- Video đầu ra dài hơn hoặc ngắn hơn video gốc.
- Còn sót chữ ngôn ngữ cũ trên bất kỳ khung hình nào.
- Thêm chữ, logo, lời thoại, hiệu ứng hay bất cứ nội dung nào không có trong bản gốc.
- Một tab lỗi làm hỏng hoặc dừng các tab khác.
- Lộ API key: key không được ghi vào log, không lên giao diện ngoài ô Cài đặt, không
  gửi đi đâu ngoài Google và ElevenLabs.

## 3. Ràng buộc

- Chạy trên Windows (bản build Windows đã làm), cùng mã nguồn với bản macOS.
- **Nội dung giữ đúng bản gốc:** kịch bản giọng và chữ trên hình giữ nguyên ý và nguyên
  các lời hứa của bản gốc (người dùng đã chọn vậy, chấp nhận rủi ro bị Meta gỡ quảng
  cáo). Chỉ đổi ngôn từ cho tự nhiên. **Riêng bài đăng** Gemini viết thì phải theo chính
  sách Facebook.
- Gemini gọi qua **Gemini API bằng API key** tạo trong Google AI Studio, ở project đã gắn
  tín dụng Google AI Ultra của người dùng (gói trả phí, không phải gói miễn phí). Không
  dùng Gemini CLI.
- ElevenLabs dùng key sẵn có trong Cài đặt. Hệ thống tự chọn giọng theo lựa chọn nam/nữ.
- Video gốc lưu trên máy. Chỉ có ba thứ đi ra ngoài: video gửi lên Gemini (Files API),
  chữ gửi ElevenLabs, và yêu cầu tải gửi Facebook.
- Theo quy ước của repo: mỗi file mới có SPDX header, mọi chuỗi giao diện qua
  `I18n.t(...)` (có bản tiếng Việt), log qua `log::`, các tên `concat*` lưu trữ giữ
  nguyên, không gọi tới máy chủ Concat.

## 4. Các hướng đã cân nhắc

| Hướng | Mô tả | Đánh đổi |
|---|---|---|
| **1. Quy trình cố định trong PAO, mỗi tab một tiến trình ngầm** *(đã chọn)* | Bấm Start, PAO chạy một tiến trình con (worker) làm lần lượt các bước bằng mã Rust; Gemini chỉ lo hiểu nội dung và viết chữ. | Nhanh, ổn định, song song thật, không tốn hạn mức Claude. Các bước cố định trong mã; lời dặn cho Gemini nằm trong file chữ sửa được. |
| 2. Claude tự làm theo prompt mẫu ẩn | Start gửi prompt cho Trợ lý Claude của tab, Claude tự gọi công cụ. | Linh hoạt, nhưng chậm, kết quả mỗi lần một khác, dễ chạm giới hạn gói Claude khi làm hàng loạt, và phải sửa lớn cửa sổ để chạy nhiều project cùng lúc. |
| 3. App xử lý hàng loạt riêng, PAO chỉ để sửa | Một app nhỏ bên ngoài gọi PAO headless. | Xây nhanh nhất nhưng thành hai app, trái yêu cầu "giao diện như hiện tại, chỉ thêm tab". |

**Người dùng chọn Hướng 1.**

## 5. Những gì đã quyết

### 5.1 Tab và project
- Thanh tab mới nằm dưới thanh tiêu đề. Mỗi tab là một **job**, gắn với một thư mục
  project `<Thư mục làm việc>/<tên-video>/` (thư mục làm việc mặc định là
  `Videos\PAO Batch`, đổi được trong Cài đặt).
- Nút "+ Thêm video" mở hộp thoại: dán **nhiều link** (mỗi dòng một link) hoặc kéo thả
  file MP4 có sẵn, chọn ngôn ngữ và giọng (áp cho tất cả, sửa riêng từng tab được), rồi
  bấm **Start edit**, hoặc chỉ "Thêm" để bấm Start sau.
- Danh sách tab cùng trạng thái lưu trong `batch.json` ở thư mục cấu hình của PAO. Mở
  lại PAO thì tab hiện lại. Job đang chạy dở khi PAO tắt sẽ chạy lại từ bước chưa xong:
  mỗi bước ghi kết quả ra file trong thư mục project, có thì bỏ qua.
- Tab đang chạy hiện tiến độ từng bước và nút Huỷ. Tab xong hoặc lỗi thì mở được vào
  màn hình dựng như bây giờ.
- Cửa sổ chính vẫn chỉ mở **một** project. Bấm vào tab đã xong là mở project của tab đó
  (cơ chế mở/đóng project hiện có); khung chat Claude tự chuyển theo. Tab đang chạy chưa
  mở vào dựng được, vì worker đang giữ khoá project (`concat.lock`).
- Đóng tab chỉ bỏ nó khỏi danh sách, không xoá file. Nếu tab đang chạy thì hỏi trước rồi
  mới huỷ worker.

### 5.2 Worker
- Thêm chế độ khởi chạy `PAO --batch-job <job.json>`: không cửa sổ, log ra file
  `pao-batch-<job>.log`, nạp key Gemini và ElevenLabs như `--mcp` đang làm
  (`load_speech_keys`).
- Cửa sổ chính sinh worker, đọc tiến độ qua stdout (mỗi dòng một JSON:
  `{step, progress, message}`) và giữ handle để huỷ.
- Mỗi worker là một tiến trình riêng, có khe xuất video riêng, nên xuất song song được.
- Giới hạn chạy cùng lúc mặc định **3 worker** (đổi được trong Cài đặt). Job còn lại
  xếp hàng.
- Worker dùng thẳng thư viện `concat-api` (`Api`, các `Command` qua `edit.apply`), cùng
  đường sửa với cửa sổ và MCP, nên project mở ra trong cửa sổ là một project PAO bình
  thường, sửa và hoàn tác được.

### 5.3 Các bước của quy trình (mỗi bước ghi file kết quả trong `<project>/batch/`)
1. **Tải** (`source.mp4`): dùng yt-dlp (một file exe đi kèm PAO, đặt cạnh `PAO.exe`) với
   cookie Facebook của người dùng (`cookies.txt` nhập một lần trong Cài đặt). Link lỗi
   thì tab chuyển sang trạng thái "Cần mã nguồn trang": ô dán mã nguồn trang như bước 3
   của fdown.vn, PAO tự tìm link MP4 chất lượng cao nhất trong mã đó và tải về. Cách thứ
   ba là kéo thả file MP4.
2. **Phân tích bằng Gemini** (`analysis.json`): đẩy video qua Files API rồi yêu cầu trả
   JSON có schema cố định (structured output):
   - `voice`: các đoạn lời thoại gốc `{start, end, text_original, meaning}`;
   - `texts`: mọi chữ ngôn ngữ cũ trên hình
     `{start, end, box: [x,y,w,h] theo phần nghìn khung, bg_color, text_color, text_original, kind}`,
     với `kind` thuộc caption, graphic, packaging, number;
   - `product`, `offers`: tên sản phẩm và các ưu đãi trong video;
   - `language_source`.

   Chữ đã sẵn bằng ngôn ngữ đầu ra, bao bì sản phẩm, con số và chữ đã bị làm mờ thì đánh
   dấu `keep`.
3. **Viết kịch bản** (`script.json`): gửi Gemini `analysis.json` cùng độ dài từng đoạn.
   Gemini trả cho từng đoạn lời thoại một câu bằng ngôn ngữ đầu ra, độ dài nói ước lượng
   vừa khung giờ gốc, và bản dịch cho từng chữ trên hình (cùng vị trí, cùng thời gian).
   Giữ nguyên ý và lời hứa, chỉ đổi ngôn từ. Không thêm câu mới.
4. **Tách giọng gốc** (`music.wav`): bộ tách giọng có sẵn của PAO
   (`concat-speech::isolate`) giữ phần không phải giọng nói (nhạc, tiếng động).
5. **Lồng giọng** (`vo/*.wav`): ElevenLabs đọc từng đoạn với giọng theo lựa chọn. Đoạn
   nào dài hơn khung giờ gốc thì đọc lại nhanh hơn (tốc độ tối đa 1,2), vẫn dài thì co
   bằng bộ kéo giãn có sẵn (`concat-stretch`), tối đa thêm 15%. Vẫn vượt nữa thì nhờ
   Gemini viết lại câu đó ngắn hơn, tối đa 2 lần.
6. **Dựng** (project PAO): video gốc ở track dưới, audio gốc thay bằng `music.wav`, các
   đoạn giọng mới đặt đúng giờ, giảm nhạc khi có giọng (`clips.autoDuck`). Mỗi chữ cần
   thay là một ô chữ (`AddTextClip`) đúng vị trí và thời gian, nền đặc lấy màu
   `bg_color`, bo góc, padding đủ che kín ô cũ (phủ rộng hơn ô gốc khoảng 4%), font đủ
   dấu, chữ tự co cho vừa ô.
7. **Soát chữ sót**: xuất bản nháp nhanh (720p), gửi Gemini hỏi còn chữ ngôn ngữ cũ ở đâu
   (cùng schema `texts`). Còn sót thì thêm hoặc nới ô, lặp tối đa 2 vòng. Vẫn còn sót
   thì tab báo "Cần xem lại" kèm danh sách mốc giờ, không tự đánh dấu là xong.
8. **Xuất** (`<project>/exports/<tên>-ph.mp4`): 1080×1920, H.264, cùng độ dài và khung
   hình/giây gốc. Kiểm tra độ dài sau xuất, lệch quá 1 khung là báo lỗi.
9. **Bài đăng** (`<project>/exports/<tên>-caption.txt`): Gemini viết bằng ngôn ngữ đầu
   ra theo lời dặn kiểu "chuyên gia nội dung bán hàng Facebook": ngắn, cuốn hút, đủ thông
   tin (sản phẩm, ưu đãi, cách đặt), có lời kêu gọi mua và hashtag, **tuân thủ chính sách
   Facebook** (không ảnh trước/sau, không hứa hẹn sức khoẻ cụ thể, không nhắm vào ngoại
   hình người xem). Tab hiện bài đăng kèm nút Sao chép.

### 5.3a Ngôn ngữ đầu ra "Philippines" (người dùng đã chọn)
- **Chữ trên hình: tiếng Anh**, giọng văn quảng cáo kiểu Philippines (ngắn, dễ hiểu).
- **Giọng đọc: Taglish**, tức tiếng Tagalog trộn tiếng Anh tự nhiên như người bán hàng
  online ở Philippines vẫn nói. Tên sản phẩm, con số và các từ bán hàng quen thuộc
  ("order now", "free delivery") giữ tiếng Anh.
- Khi kiểm tra chữ sót, "ngôn ngữ cũ" là mọi chữ không phải tiếng Anh (trừ bao bì).
- ElevenLabs: model đa ngôn ngữ mới nhất có hỗ trợ tiếng Filipino, `language_code` là
  Filipino. Giọng nam và nữ chọn sẵn trong `batch-languages.json` từ thư viện giọng
  ElevenLabs, ưu tiên giọng có giọng điệu Philippines, người dùng đổi được.

### 5.4 Ngôn ngữ và giọng là cấu hình, không phải mã
File `batch-languages.json` đi kèm PAO, người dùng sửa được. Mỗi ngôn ngữ đầu ra có:
- mã hiển thị;
- dặn dò cho Gemini (ngôn ngữ nói, ngôn ngữ chữ);
- `language_code` cho ElevenLabs;
- `voice_id` cho nam và cho nữ;
- model ElevenLabs.

Thêm ngôn ngữ sau này chỉ cần thêm một mục vào file này. Đoạn mã ElevenLabs hiện đang
cố định tiếng Mông Cổ sẽ đổi sang nhận `language_code` và `voice_id` truyền vào; giọng
Mông Cổ cũ vẫn chạy như trước.

### 5.5 Lời dặn cho Gemini
Ba file chữ: `prompts/analyze.md`, `prompts/script.md`, `prompts/caption.md`. Chúng nằm
trong thư mục cấu hình PAO; lần chạy đầu PAO chép bản mặc định ra, người dùng sửa được.
Đây chính là "prompt mẫu ngầm" mà Start edit chạy.

### 5.6 Cài đặt và tài khoản
- Ô mới trong Cài đặt: **Gemini API key**, **model Gemini** (mặc định là bản Pro mới
  nhất có trong API, chọn từ danh sách lấy bằng `models.list`), **cookie Facebook**
  (chọn file `cookies.txt`), **thư mục làm việc**, **số video chạy cùng lúc**.
- Key Gemini lưu cạnh key ElevenLabs. Trên Windows thì mã hoá bằng DPAPI của Windows
  (key ElevenLabs cũng chuyển sang cách này); macOS dùng Keychain. Không ghi key ra log.
- Hướng dẫn bằng tiếng Việt ngay cạnh ô key: vào AI Studio bằng tài khoản Ultra, nhận
  tín dụng Ultra, gắn thanh toán, tạo key.

### 5.7 Các quyết định của người viết thiết kế (người dùng kiểm lại khi đọc)
- **Bao bì sản phẩm** (`kind = packaging`) không bao giờ bị tính là chữ sót, ở cả bước
  7 lẫn khi kiểm thử chấp nhận. Lý do: không xoá chữ trên sản phẩm thật, và ba video mẫu
  có bao bì bằng tiếng Anh.
- **Chữ không nằm trên ô nền đặc** (chữ viền hoặc bóng đè lên hình, chữ trong đồ hoạ)
  vẫn được che bằng ô bo góc mới, màu nền lấy từ vùng quanh chữ. Ô chạy theo chữ nếu chữ
  di chuyển. Lý do: người dùng muốn mọi chữ mới đều bo góc, và đây là "thay chữ" chứ
  không phải thêm nội dung. Không che được (chữ phủ quá nửa khung) thì tab báo "Cần xem
  lại".
- **Thời điểm chữ xuất hiện và biến mất phải chính xác tới từng khung hình.** Gemini chỉ
  xem khoảng 1 khung/giây, nên mốc giờ của Gemini chỉ dùng làm điểm khởi đầu. PAO tự dò
  từng khung quanh mốc đó: so màu nền ô trong vùng hộp chữ để tìm khung đầu và khung cuối
  ô gốc xuất hiện. Ô mới phủ dư mỗi đầu 2 khung. Lý do: "còn sót chữ cũ" là thất bại;
  ô che dư 2 khung thì mắt không thấy.
- **Lời thoại vẫn không vừa** sau 2 lần viết ngắn lại: được nói lấn vào khoảng lặng ngay
  sau đoạn đó, nếu có. Nếu không có khoảng lặng thì tab báo "Cần xem lại" kèm mốc giờ.
  Không bao giờ cắt cụt câu. Thứ tự xử lý: lấn vào khoảng lặng trước, rồi mới đọc nhanh
  hơn hoặc co âm thanh.
- **Video gốc không phải khổ 9:16:** giữ đúng tỉ lệ gốc, phóng lên chiều rộng 1080. Không
  cắt khung, không thêm viền đen (thêm viền là thêm nội dung, cắt khung là mất chữ hoặc
  hình).
- **Giá tiền, số điện thoại, ưu đãi:** giữ đúng bản gốc, theo quyết định "giữ đúng bản
  gốc" của người dùng. Riêng số tiền có đơn vị tiền tệ nước ngoài (ví dụ tugrik) thì vẫn
  giữ, nhưng tab báo "Cần xem lại" để người dùng tự sửa. Ba video mẫu chỉ có ưu đãi dạng
  phần trăm và "mua 3 tặng 1", không có giá tiền.

## 6. Để lại cho người xây

- Cấu trúc crate: đề xuất crate mới `concat-batch` (tải, Gemini client, các bước), worker
  nằm trong binary `concat`, giao diện tab trong `crates/concat/ui/`. Có lý do hợp lý thì
  đặt khác.
- Cách tự co cỡ chữ cho vừa ô, chọn font mặc định đủ dấu tiếng Philippines.
- Định dạng chi tiết của `job.json` và các dòng tiến độ.
- Thời gian chờ và số lần thử lại khi gọi API (gợi ý: thử lại có giãn cách khi gặp
  429/5xx).
- Đóng gói yt-dlp: phiên bản và cách cập nhật (Facebook đổi cách chặn thường xuyên, nên
  cần nút "Cập nhật bộ tải" trong Cài đặt).

## 7. Kiểm thử chấp nhận

Ba video mẫu trong `C:\Users\NC\Downloads\FDown.vn_*.mp4`, cùng ít nhất một link reel
Facebook riêng tư:
- Chạy 3 video song song, cả 3 xong mà không tab nào chặn tab nào.
- Độ dài mỗi video đầu ra bằng video gốc, lệch không quá 1 khung.
- Bước soát (7) và người xem tay đều không thấy chữ tiếng Mông Cổ còn sót.
- Giọng đúng giới tính đã chọn, không chồng lên giọng gốc.
- Tắt PAO giữa chừng rồi mở lại: tab còn đó và chạy tiếp được.
- Mở một tab đã xong: sửa và hoàn tác được, chat với Claude được.
