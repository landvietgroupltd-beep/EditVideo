# Hướng dẫn dùng PAO

<img src="../assets/brand/pao-logo.png" alt="PAO" width="160">

PAO là trình dựng video tiếng Việt cho người làm video ngắn TikTok, Reels và Shorts để bán hàng, xây dựng trên Concat (phần mềm tự do, giấy phép AGPL-3.0). Tài liệu này nói những gì PAO thêm vào; phần còn lại như cắt ghép, hiệu ứng hay xuất video dùng như bình thường.

## Trợ lý Claude trong app

Mặc định PAO mở ở **chế độ chat nhẹ**: khi mở dự án hoặc bấm vào một tab dựng hàng loạt đã xong, khung chat Trợ lý Claude nằm rộng ở giữa màn hình và trình chỉnh sửa dòng thời gian (xem trước, GPU, tạo ảnh mẫu) chưa khởi chạy để máy nhẹ nhất. Khi cần tự kéo cắt, bấm **Chỉnh sửa tay** trên thanh tiêu đề (hoặc trên dải kết quả tab) để mở trình chỉnh sửa đầy đủ; bấm **Về chế độ chat** để quay lại và giải phóng tài nguyên GPU/xem trước. Muốn PAO luôn mở thẳng trình chỉnh sửa như trước, bật **Mở trình chỉnh sửa khi khởi động** trong **Cài đặt › Giao diện**.

Bấm ⌘J để mở khung chat trong trình chỉnh sửa. Trợ lý chạy bằng Claude Code trên máy, dùng gói Claude anh đang có, không cần API key. Trợ lý sửa thẳng dự án đang mở. Mỗi lần nó sửa là một bước hoàn tác, nên bấm ⌘Z là quay lại được.

- **Đăng nhập, đăng xuất:** ngay trong khung chat, dưới dòng trạng thái, có dòng tài khoản cho biết đang đăng nhập bằng email nào, gói gì, kèm nút **Đăng xuất**, hoặc nút **Đăng nhập** khi chưa đăng nhập. Phần này cũng có trong Cài đặt › Tự động hóa, mục **Tài khoản Claude**. Bấm **Đăng nhập** là trang của Anthropic mở trong trình duyệt; anh đồng ý xong là PAO tự nhận. Nếu trang hiện mã thay vì tự quay lại, dán mã vào ô hiện ra bên dưới rồi bấm **Gửi mã**. Bấm **Đăng xuất** thì cuộc chat đang chạy dừng lại. Khi Trợ lý báo chưa đăng nhập, thẻ báo cũng có nút **Đăng nhập**; đăng nhập xong Trợ lý tự chạy lại. Luôn đăng nhập bằng gói Claude (Pro, Max), không dùng API key.
- **Chọn model:** Sonnet, Opus, Haiku, Fable, mặc định theo gói Claude, hoặc gõ ID tuỳ ý.
- **Việc trợ lý làm được:** cắt, ghép, thêm chữ, thêm hiệu ứng, tự xoá khoảng lặng, tự giảm nhạc khi có giọng, thêm hoạt ảnh vào/ra/lặp, tự canh khung theo người, xuất video.
- **Làm phụ đề từ giọng nói:** nhờ trợ lý "làm phụ đề karaoke cho clip này". Trợ lý nghe clip bằng Whisper (tiếng Việt trong cửa sổ tiếng Việt), tự sửa những chỗ nghe nhầm như tên hãng, giá, số điện thoại, rồi đặt phụ đề với hiệu ứng chữ anh muốn. Nhờ thêm "tô màu từ khoá" thì giá và từ bán hàng cũng được tô.
- **Lồng tiếng:** nhờ trợ lý "đọc các phụ đề này thành giọng" hoặc "đọc kịch bản này từ giây thứ 2". Trợ lý đọc bằng giọng tiếng Việt đã tải trong Cài đặt › Lời đọc, đặt mỗi câu đúng chỗ, cả loạt là một bước hoàn tác. Chưa tải giọng tiếng Việt thì trợ lý báo cần tải.
- **Hiệu ứng âm thanh và nhạc nền:** nhờ trợ lý "thêm tiếng vút ở mỗi chỗ chuyển cảnh", "thêm tiếng ting ting lúc hiện giá" hoặc "thêm nhạc nền sôi động cho cả video". Trợ lý chọn trong kho âm thanh có sẵn của app, đặt đúng chỗ; mỗi âm thanh là một bước hoàn tác.

## Mẫu có sẵn

Trong thư viện, mở trang **Mẫu**. Kệ **Mẫu có sẵn** có bốn mẫu video bán hàng 9:16 đi kèm app: *Flash sale*, *Giới thiệu sản phẩm*, *Review nhanh* và *Đập hộp*. Mỗi mẫu ghi số clip cần và độ dài.

Bấm **Dùng mẫu**, rồi chọn các clip của anh theo thứ tự mẫu gợi ý. App tạo ngay một dự án mới: clip vào đúng chỗ, có sẵn chữ và hiệu ứng, chỉ việc sửa chữ rồi xuất video. Chọn ít clip hơn mẫu cần thì có clip được dùng lại.

## Phụ đề

Mở bảng **Phụ đề** từ thanh công cụ, hoặc chuột phải vào một clip có tiếng.

- **Nhận giọng:** dùng Whisper large-v3-turbo, mặc định là tiếng Việt. Mốc thời gian lấy theo từng từ.
- **Độ dài:** Cả câu, Cụm ngắn (mặc định, kiểu TikTok, tối đa 4 từ) hoặc Từng từ.
- **Hiệu ứng chữ:**
  - *Tô sáng chữ đang đọc:* chữ đang được đọc đổi sang màu riêng.
  - *Karaoke:* các chữ đã đọc lần lượt đổi màu.
  - *Hộp màu sau chữ đang đọc:* hiện một hộp màu phía sau chữ đang đọc.
  - *Hiện dần từng chữ:* chữ hiện ra đúng lúc được đọc.

  Màu tô được chọn tự động: khác màu chữ, đọc rõ trên nền (plate), và chỉ tô phần ruột chữ, giữ nguyên viền. Đổi kiểu chữ cho cả làn phụ đề thì màu tô cũng tự chọn lại, trừ khi anh đã tự đặt màu riêng. Sửa chính tả trong phụ đề sau khi tạo thì phần tô sáng vẫn đi đúng chữ.
- **Tô màu từ khóa bán hàng:** bật công tắc này thì các từ như giảm giá, freeship, mua ngay, chính hãng, cùng giá tiền và phần trăm (199k, 1.290.000đ, 50%, x2) được tô một màu riêng hợp với kiểu chữ. Cụm từ bị Độ dài cắt sang hai phụ đề, hoặc bị kịch bản tự ngắt dòng, vẫn được tô cả hai phần. Cụm nằm ở hai dòng SRT khác nhau, hai câu nói khác nhau, hay hai bên chỗ anh tự xuống dòng thì không. Số điện thoại không bị tô.
- **Nguồn phụ đề khác:** gõ kịch bản tay hoặc nhập tệp SRT. Hai cách này cũng có Hiệu ứng chữ và Tô màu từ khóa, thời gian chia theo độ dài từng chữ.

Hiệu ứng chữ còn nằm trong mục **Hiệu ứng › Chữ**: *Tô sáng từng chữ* và *Hiện từng chữ*. Áp tay lên một tiêu đề thì chữ chạy theo nhịp đều, mặc định 3 chữ mỗi giây.

## Giọng đọc tiếng Việt

- **Giọng có sẵn:** Piper (mặc định) và Mimic 3, chạy hoàn toàn trên máy. Giấy phép của từng giọng ghi trong phần Cài đặt.
- **Chuẩn hoá văn bản:** giá, phần trăm, số điện thoại và ngày tháng được đọc đúng kiểu nói của người bán hàng, ví dụ "199k" đọc thành "một trăm chín mươi chín nghìn".
- **Đọc thành giọng:** chọn các tiêu đề hoặc phụ đề rồi chuột phải › **Đọc thành giọng**. Mỗi câu được đọc đúng chỗ nó bắt đầu, dài quá thì tự đọc nhanh hơn, tối đa 1,3 lần. Cả loạt là một bước hoàn tác.

## Giọng đọc tiếng Mông Cổ

- **Giọng có sẵn: Orpheus (Bataa, giọng nam).** Chạy hoàn toàn trên máy bằng llama.cpp đi kèm PAO.app, đọc rõ nhất trong các giọng đã thử (máy nghe chỉ sai khoảng 6% ký tự). Một đoạn 17 giây đọc mất khoảng 40 giây. Cần macOS 13.3 trở lên.
- **Giấy phép:** tác giả ghi Apache-2.0, nhưng mô hình được dạy bằng giọng ElevenLabs tổng hợp, nên kiểm tra kỹ trước khi dùng cho video bán hàng.
- **Cài đặt:** mô hình nặng khoảng 3,6 GB và chưa có chỗ để tải về. Chép thư mục `orpheus-mn-q8` từ máy đã có (hoặc từ `mo-hinh/tts-models` trong thư mục bàn giao) vào thư mục `tts-models` trong thư mục dữ liệu của PAO. Cài đặt › Lời đọc sẽ hiện "Tiếng Mông Cổ · Orpheus (Bataa)" là đã sẵn sàng.
- **Dùng:** chọn mô hình Tiếng Mông Cổ trong bảng Đọc thành giọng, hoặc nhờ trợ lý "đọc kịch bản này bằng giọng Mông Cổ".
- **Chữ số:** giá, phần trăm và số tự đổi thành chữ tiếng Mông Cổ, ví dụ "50000₮" đọc thành "тавин мянган төгрөг".
- **Giọng nữ và nam qua mạng: ElevenLabs.** Trong tài khoản ElevenLabs, vào Developers › API keys, tạo khoá (bắt đầu bằng `sk_`) rồi dán vào Cài đặt › Lời đọc › Khoá API ElevenLabs. Sau đó chọn "Tiếng Mông Cổ · ElevenLabs (qua mạng)" trong bảng Đọc thành giọng, giọng nữ Sarah hoặc giọng nam George, hoặc nhờ trợ lý đọc bằng ElevenLabs. Đọc bằng mô hình Eleven v4. Cần mạng; chữ cần đọc được gửi tới ElevenLabs và trừ vào số ký tự của tài khoản. Muốn dùng âm thanh để bán hàng thì tài khoản phải là gói trả phí (gói miễn phí không được dùng thương mại).

## Âm thanh

- **Kho âm thanh có sẵn:** trong thư viện, mở trang **Âm thanh**, kệ **Âm thanh có sẵn** chia theo nhóm: Tiếng vút (chuyển cảnh), Va chạm, Dâng trào, Tiếng bật (chữ, sticker hiện ra), Chuông & ting ting (giá, tiền), Vui nhộn, Âm thanh môi trường và Nhạc nền. Nhấp vào một âm thanh để nghe thử, nhấn **+** để thêm tại đầu phát, hoặc kéo thả vào dòng thời gian. Âm thanh đi kèm app, không cần mạng, và đều miễn phí bản quyền (CC0): dùng cho video bán hàng thoải mái, không phải ghi nguồn.
- **Âm thanh của tôi:** nhập tệp âm thanh của anh một lần, sau đó dùng được ở mọi dự án.
- **Xoá khoảng lặng:** vào Thuộc tính › Âm thanh của một clip có tiếng. App dò giọng nói rồi cắt bỏ các đoạn im lặng và kéo liền lại.
- **Tự giảm nhạc khi có giọng:** chuột phải vào clip nhạc. Nhạc tự nhỏ xuống còn khoảng -12 dB ở những chỗ có người nói, rồi to lại sau đó. Nếu clip đã có keyframe âm lượng anh tự đặt, như fade-in, thì vẫn giữ nguyên.

## Chữ và nhãn

- **Kệ "Tiếng Việt"** trong trang Chữ: các mẫu chữ dùng font đủ dấu.
- **Kệ "Nhãn bán hàng":** SALE, -50%, GIẢM GIÁ, GIÁ SỐC, 199K, giá cũ gạch ngang, FREESHIP, MUA NGAY, CHỈ HÔM NAY và các nhãn khác.
- **Hiệu ứng, bộ lọc, chuyển cảnh mang tên tiếng Việt.** Ô tìm kiếm gõ không dấu cũng ra: gõ "mo" ra "Làm mờ", gõ tiếng Anh cũng được.

## Xuất video

- **Preset TikTok / Reels / Shorts:** chọn ngay đầu nhóm Output trong bảng Xuất. Video ra cỡ 1080×1920, giữ nhịp khung hình của timeline, nén H.264 khoảng 10 Mbps, tiếng AAC. Như vậy app đăng lên nén lại lần nữa vẫn còn đẹp, mà một phút video chỉ khoảng 75 MB. Có thêm preset YouTube 16:9. Preset không hợp với khung hình của timeline thì hiện mờ, và app ghi rõ lý do.
- **Nhớ thư mục xuất:** thư mục anh chọn lần trước sẽ là nơi lưu mặc định cho các lần xuất sau, kể cả sau khi mở lại app.

## Tự canh khung theo người

Quay ngang 16:9 mà đăng dọc 9:16: chuột phải vào clip video trên timeline dọc › **Tự canh khung theo người**. App phóng clip cho kín chiều cao khung, tìm người trong clip vài lần mỗi giây, rồi đặt keyframe vị trí ngang để khung lướt theo người, không giật và không lộ mép. Việc tìm người chạy trên máy bằng model có sẵn trong app, không tải gì thêm.

Cả việc là một bước hoàn tác. Muốn bỏ thì chuột phải › **Bỏ canh khung**. Clip đang xoay, hoặc đã có keyframe tỷ lệ, vị trí dọc hay kéo giãn, thì không canh được: bỏ các keyframe đó trước.

## Vùng an toàn TikTok/Reels

Với timeline 9:16, bấm nút vùng an toàn trên khung xem trước. App tô mờ những chỗ giao diện TikTok/Reels che mất: cột nút bên phải, dải chú thích phía dưới, thanh trên cùng. Chữ và sản phẩm nên đặt trong khung an toàn còn lại.

## Hoạt ảnh

Trong phần Thuộc tính của clip, mục **Hoạt ảnh** có ba trang: Vào, Ra và Lặp. Một số kiểu có sẵn: Hiện dần, Trượt từ phải, Trượt từ trái, Phóng to, Xoay vào, Nhịp đập, Bồng bềnh, Nhấp nháy.

## Dựng hàng loạt

Dùng khi anh có nhiều video Facebook (reel, video công khai, hoặc video riêng tư mà tài khoản của anh xem được) cần đổi sang bản Philippines: chữ trên hình thành tiếng Anh, giọng đọc thành Taglish (tiếng Tagalog trộn tiếng Anh như người bán hàng online ở Philippines). Mỗi video là một tab, PAO làm ngầm từ đầu đến cuối.

### Cài đặt một lần

Mở **Cài đặt › Dựng hàng loạt**.

1. **Antigravity (nguồn chính).** Cài Antigravity và đăng nhập bằng tài khoản Google Ultra của anh. Mục **Antigravity** hiện chấm xanh kèm hạn mức còn lại (tuần và 5 giờ); bấm **Làm mới** để xem lại. Nếu hiện "Không tìm thấy Antigravity" thì cài Antigravity và đăng nhập tài khoản Google rồi bấm **Làm mới**. Ô **Mô hình Antigravity** để mặc định (`gemini-4-carbon-medium`) là được.
2. **Gemini API key (dự phòng, gói miễn phí).** Vào aistudio.google.com → Get API key → Copy, dán vào ô **Gemini API key**. Khoá này chỉ dùng khi Antigravity hết hạn mức hoặc chưa đăng nhập. Nếu máy đã đặt biến môi trường `GEMINI_API_KEY` thì ô ghi "Đang dùng biến môi trường GEMINI_API_KEY" và không cần dán. Ô **Mô hình Gemini API** để mặc định (`gemini-3.5-flash`).
3. **Nguồn Gemini.** Để **Tự động (Antigravity → API key)**: PAO dùng Antigravity trước, hết hạn mức thì tự chuyển sang API key. Có thể chọn **Chỉ Antigravity** hoặc **Chỉ API key**.
4. **Khoá ElevenLabs.** Dán vào ô **Khoá API ElevenLabs** ở **Cài đặt › Lời đọc**. PAO dùng số ký tự sẵn có trong tài khoản ElevenLabs của anh.
5. **Thêm hai giọng vào ElevenLabs.** Trên elevenlabs.io, vào thư viện giọng (Voice Library), thêm hai giọng sau vào **My Voices**: **Lyn Advertising - Commercial Promo VO** (giọng nữ) và **Boy Advertising** (giọng nam). Chưa thêm thì PAO không đọc được.
6. **Tệp cookies Facebook (chỉ cần cho video riêng tư).** Đăng nhập Facebook trên trình duyệt, xuất cookie ra tệp `cookies.txt` bằng một tiện ích xuất cookie, rồi bấm **Chọn…** ở mục **Tệp cookies Facebook**. Video công khai không cần bước này.

Cũng trong trang này: **Thư mục làm việc** (mặc định `Videos\PAO Batch`), **Số video chạy cùng lúc** (1 đến 6; mặc định 3, hoặc 1 khi chọn Chỉ API key vì gói miễn phí cho ít lượt gọi) và **Bộ tải video (yt-dlp)** với nút **Cập nhật bộ tải**: bấm khi link Facebook bỗng không tải được nữa, dòng bên cạnh cho biết kết quả.

- **Chế độ an toàn quảng cáo (chính sách Facebook):** mặc định tắt (giữ nguyên nội dung gốc). Khi bật, PAO tự động viết lại lời thoại, chữ trên video (kể cả chữ tiếng Anh có sẵn) và caption Facebook để bỏ cam kết giảm cân/đốt mỡ/thải độc, cam kết theo số ngày/đêm, câu nhắm vào ngoại hình người xem, khan hiếm ảo và kêu gọi để lại số điện thoại, đồng thời giữ nguyên tên sản phẩm và ưu đãi thật; nếu sau khi thử lại vẫn còn câu nghi vi phạm, PAO ghi chú vào mục cần rà soát chứ không dừng việc. **Lưu ý:** chế độ này chỉ xử lý lời và chữ, **không sửa hình ảnh gốc** nên các cảnh khoe eo thon hoặc cận cảnh cơ thể vẫn có thể bị Facebook từ chối quảng cáo; khi lên chiến dịch quảng cáo, nhớ đặt **độ tuổi đối tượng từ 18+**.
- **Chọn và nghe thử giọng đọc:** trong **Cài đặt › Dựng hàng loạt**, hộp thoại **Thêm video** và bảng tab đang chờ, mục **Giọng đọc** cho chọn 4 giọng sẵn gồm **Lyn — nữ, tiếng Anh**, **Lyn — nữ, Taglish**, **Boy — nam, tiếng Anh**, **Boy — nam, Taglish** (chữ trên video luôn là tiếng Anh). Bấm **▶ Nghe thử** ngay bên cạnh để nghe mẫu 10 giây trực tiếp trong PAO (chạy hoàn toàn ngoại tuyến, không tốn hạn mức; bấm lại hoặc đổi giọng để dừng). Nhớ giữ cả hai giọng (**Lyn Advertising - Commercial Promo VO** và **Boy Advertising / Alexander**) trong mục **My Voices** trên ElevenLabs (giọng Lyn hiện đang gọi trực tiếp từ thư viện công khai nên có thể bị đổi nếu không lưu sẵn).

### Dùng hằng ngày

1. Bấm **Thêm video** trên thanh tab.
2. Dán link, mỗi dòng một link, hoặc bấm **Chọn tệp…** để chọn các tệp MP4 trong máy (hoặc kéo thả tệp MP4 vào cửa sổ).
3. Chọn **Ngôn ngữ** (hiện có Philippines) và **Giọng đọc** **Nam** hoặc **Nữ**. Lựa chọn áp cho cả loạt; muốn khác thì sửa riêng từng tab khi tab chưa chạy.
4. Bấm **Bắt đầu dựng**. Hoặc bấm **Thêm** để thêm tab mà chưa chạy, rồi bấm **Bắt đầu dựng** trên từng tab sau.

Các tab chạy ngầm cùng lúc, tối đa bằng số anh đặt trong Cài đặt; tab dư hiện **Đang chờ tới lượt**. Anh chuyển qua lại giữa các tab thoải mái, không tab nào làm tab khác dừng; bấm lại tab đang chọn để về trình chỉnh sửa. Tắt PAO rồi mở lại vẫn thấy đủ tab, và tab đang dở tự chạy tiếp từ bước chưa xong. Bấm **Huỷ** trên tab để dừng riêng tab đó. Đóng tab chỉ bỏ nó khỏi thanh tab, không xoá tệp; tab đã đóng nằm trong mục **Đã đóng** ở cuối thanh tab, bấm vào để mở lại bất cứ lúc nào.

### Trạng thái và cách xử lý

- **Chưa bắt đầu:** tab đã thêm nhưng chưa chạy; bấm **Bắt đầu dựng**.
- **Đang chờ tới lượt:** tab sẽ chạy ngay khi một video đang chạy xong.
- **Đang xử lý:** tab hiện bước đang làm (Tải video, Phân tích video, Viết kịch bản mới, Tách nhạc nền, Thu giọng đọc, Dựng dự án, Kiểm tra kết quả, Xuất video, Viết nội dung bài đăng). Chưa mở vào dựng được cho tới khi xong.
- **Cần mã nguồn trang:** PAO không tải trực tiếp được link (thường là video riêng tư hoặc Facebook chặn). Làm theo các bước hiện trên tab: chép dòng view-source rồi mở nó trong Chrome, nhấn Ctrl+A rồi Ctrl+C để chép cả trang, bấm vào ô trên tab và nhấn Ctrl+V, rồi bấm **Tải bằng mã nguồn**. PAO tự tìm video trong mã nguồn và chạy tiếp. Hoặc tải video về máy rồi thêm lại bằng tệp MP4.
- **Xong, cần xem lại:** video đã dựng xong nhưng có chỗ PAO không chắc. Tab ghi "Cần xem lại các mốc" kèm thời gian, ví dụ lời đọc không vừa chỗ trống, chữ phủ quá nửa khung, hoặc số tiền có đơn vị tiền tệ nước ngoài (PAO giữ nguyên như bản gốc để anh tự sửa). Mở tab, xem các mốc đó và sửa nếu cần.
- **Bị lỗi:** một bước thất bại. Tab nói bước nào và vì sao (hết hạn mức Gemini, sai khoá, Antigravity chưa đăng nhập, mất mạng). Sửa nguyên nhân rồi bấm **Chạy lại**; PAO bỏ qua các bước đã xong.
- **Đã huỷ:** tab đã dừng; bấm **Chạy lại** để làm tiếp.

### Kết quả

- Video nằm trong thư mục làm việc: `<Thư mục làm việc>/<tên-video>/exports/<tên>-ph.mp4`, khổ 1080 rộng, cùng độ dài video gốc. Video không phải 9:16 thì giữ đúng tỉ lệ gốc, không cắt và không thêm viền. Bấm **Mở thư mục** trên tab để tới đó.
- Bên cạnh có tệp `<tên>-caption.txt` chứa **Nội dung đăng**, cũng hiện ngay trên tab.
- Bấm vào tab đã xong để mở dự án trong màn hình dựng: sửa tiếp, hoàn tác, và nhờ trợ lý Claude sửa như mọi dự án khác. Chữ trên bao bì sản phẩm thật được giữ nguyên.

### Hạn mức

Antigravity dùng hạn mức của tài khoản Ultra (xem số còn lại ở Cài đặt › Dựng hàng loạt), API key dùng gói miễn phí, ElevenLabs dùng số ký tự sẵn có trong tài khoản. Khi Antigravity hết hạn mức, chế độ Tự động chuyển sang API key; khi cả hai cùng hết, tab báo "Hết hạn mức Gemini" kèm giờ có lại, anh chờ rồi bấm **Chạy lại**. Chạy nhiều video cùng lúc làm hạn mức hết nhanh hơn; khi chỉ dùng API key nên để **Số video chạy cùng lúc** là 1. Hiện chỉ hỗ trợ Facebook và ngôn ngữ Philippines.

### Riêng tư

Khoá Gemini và ElevenLabs được Windows mã hoá (DPAPI) khi lưu trên máy, chỉ tài khoản Windows của anh mở được, không ghi vào nhật ký và chỉ gửi tới Google và ElevenLabs. Video, khung hình và lời cần dịch được gửi tới Gemini (qua Antigravity hoặc API key) để phân tích, lời đọc gửi tới ElevenLabs.

## Giao diện tiếng Việt

Toàn bộ chữ trên giao diện là tiếng Việt, kể cả thông báo, lỗi và lý do một thao tác không làm được. Lỗi do bộ phận xử lý bên dưới báo ra (FFmpeg, ổ đĩa, model) cũng được dịch: thay vì "permission denied", anh đọc thấy "không có quyền truy cập". Những chữ giữ tiếng Anh là có chủ ý: đơn vị (px, fps, dB), tên định dạng (H.264, ProRes), tên thương hiệu và tên các mẫu chữ.

## Riêng tư

PAO không gửi gì về máy chủ của Concat: không kiểm tra cập nhật, không tải thư viện âm thanh online (kho âm thanh có sẵn nằm ngay trong app), không gửi dữ liệu dùng app. Giọng đọc, nhận giọng, dò khoảng lặng và tách người đều chạy trên máy. Mạng chỉ dùng khi anh tự tải model (từ trang của bên phát hành model), khi Trợ lý Claude gọi tới Claude, và khi anh chọn giọng ElevenLabs (chữ cần đọc được gửi tới ElevenLabs). Mạng cũng được dùng khi anh dựng hàng loạt (Gemini qua Antigravity hoặc API key, ElevenLabs, và Facebook qua yt-dlp). Các khoá API (ElevenLabs, Gemini) được Windows mã hoá (DPAPI) trong tệp cài đặt của PAO, chỉ tài khoản Windows của anh mở được, và không ghi vào nhật ký.
