<p align="center"><img src="docs/brand/harness-icon.png" alt="ไอคอนแอป CodeGraff" width="112"></p>

<h1 align="center">CodeGraff</h1>
<p align="center">by Standard Harness</p>

<p align="center">พื้นที่ทำงานแบบเนทีฟสำหรับเอเจนต์เขียนโค้ดบนเครื่องของคุณ</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.de.md">Deutsch</a> · <a href="README.es.md">Español</a> · <a href="README.hindi.md">हिन्दी</a> · ไทย · <a href="README.indo.md">Bahasa Indonesia</a> · <a href="README.malay.md">Bahasa Melayu</a></p>

แอป CodeGraff รวม **graff**, Claude Code, Codex, Cursor, Devin, Grok,
Hermes, Pi, OpenCode และ Antigravity ไว้ในแอปเดสก์ท็อปเดียว เริ่มใช้งานบนเครื่อง
ได้โดยไม่ต้องมีบัญชี แล้วค่อยเปิดการซิงก์เมื่อต้องการติดตามเซสชันจากอุปกรณ์ที่เชื่อถือ

## ภายใน CodeGraff

| เลือกเอเจนต์ | ทำงานกับ graff |
| :---: | :---: |
| <img src="docs/media/readme/codegraff-agents-dark.png" alt="การตั้งค่าเอเจนต์ปัจจุบันของ CodeGraff ในธีม CodeGraff Dark" width="520"> | <img src="docs/media/readme/codegraff-chat-dark.png" alt="บทสนทนาตัวอย่างกับ graff ในธีม CodeGraff Dark" width="520"> |

เลือกโมเดล ตรวจการเปลี่ยนแปลงข้างบทสนทนา และเปิดไฟล์หรือเบราว์เซอร์ในแอปได้เลย
แอปเดสก์ท็อปใช้ Rust/GPUI ส่วนแอป iOS ใช้ SwiftUI เพื่อดูเซสชันที่ซิงก์

### ทำงานร่วมกับ graff

แอป CodeGraff มีอะแดปเตอร์สำหรับ [graff](https://github.com/justrach/codegraff)
โดยเฉพาะ สัญลักษณ์และภาพด้านล่างมาจากโครงการ graff ดูที่มาและสิทธิ์ได้ใน
[ประกาศซอฟต์แวร์ภายนอก](THIRD_PARTY_NOTICES.md)

<p align="center"><img src="docs/brand/codegraff-emblem.png" alt="สัญลักษณ์ CodeGraff" width="92"> <img src="docs/brand/codegraff-workshop.png" alt="ภาพเวิร์กช็อป CodeGraff" width="188"></p>

## เริ่มจากซอร์สโค้ด

ใช้ Rust รุ่นที่ระบุใน [`rust-toolchain.toml`](rust-toolchain.toml)

| ระบบ | คำสั่ง |
| --- | --- |
| macOS | `./scripts/run-macos-dev.sh` |
| Linux | `cargo build -p harness && ./target/debug/harness` |
| Windows | `cargo run --locked -p harness` |

สคริปต์ macOS จะเปิด `target/macos-dev/Harness.app` หากต้องการเดโมแบบออฟไลน์
พร้อมเซสชันตัวอย่าง ให้ใช้ `./scripts/dev-demo.sh` อ่านคำแนะนำสำหรับ
[Windows](docs/reference/windows-development.md) และ [เบราว์เซอร์บน Linux](docs/reference/linux-browser.md)
เพิ่มเติมได้

## วิธีทำงาน

เดสก์ท็อปแต่ละเครื่องมีเอนจินและเก็บเซสชันของตัวเอง `harness` เปิด GUI ส่วน
`harness headless` เปิดเฉพาะเอนจิน แอปค้นหาเอเจนต์ที่ติดตั้งจาก `PATH`
ดูรายละเอียดที่ [สถาปัตยกรรม](ARCHITECTURE.md)

การซิงก์เป็นทางเลือก หยุดเอนจินก่อนเปลี่ยนไปใช้บัญชีที่ซิงก์:

```sh
harness daemon stop
harness login
harness daemon start
```

อุปกรณ์ในบัญชีเดียวกันสามารถอ่านและเขียนไฟล์ในพื้นที่ทำงานของกันและกันได้
เมื่อเปิด **Show ignored files** ไฟล์ที่ถูกละไว้ เช่น `.env` ก็เข้าถึงได้
จึงควรลงชื่อเข้าใช้เฉพาะอุปกรณ์ที่เชื่อถือ เซสชันเดิมยังอยู่ในโปรไฟล์ภายในเครื่อง
กลับไปได้ด้วย `harness logout` แล้วเริ่มเอนจินใหม่

## สัญญาอนุญาต

CodeGraff เผยแพร่ภายใต้ [GNU Affero General Public License รุ่น 3 ฉบับแก้ไข](LICENSE)
(AGPL-3.0 พร้อมข้อกำหนดเพิ่มเติม) ซึ่งมีโครงสร้างเดียวกับสัญญาอนุญาตของ
[CodeGraff](https://github.com/justrach/codegraff) การใช้งานผ่านเครือข่ายจะทำให้
มาตรา 13 มีผล Standard Harness Pte. Ltd., Rach Pradhan (justrach) และ Yu Xi Lim
(yxlyx) สงวนสิทธิ์ในการเสนอเวอร์ชันแบบกรรมสิทธิ์หรือแบบโฮสต์สำหรับผลงาน Harness
ต้นฉบับที่ตนเป็นเจ้าของ สัญญาอนุญาต AGPL ของผู้รับมีผลถาวร เว้นแต่ผู้รับจะละเมิดเอง
การอนุญาตเชิงพาณิชย์โดยไม่ต้องทำตาม copyleft จะมีได้ก็ต่อเมื่อทั้งสามฝ่ายให้ร่วมกัน
เป็นลายลักษณ์อักษร และเพิกถอนได้ ส่วนผลงานอื่นยังคงประกาศลิขสิทธิ์และสัญญาอนุญาต
เดิมไว้ใน [ประกาศซอฟต์แวร์ภายนอก](THIRD_PARTY_NOTICES.md)

**บริษัทต้องมีสัญญาอนุญาตเชิงพาณิชย์** ทุกเวอร์ชันหลัง v0.2.108 มีข้อกำหนดเพิ่ม
หนึ่งข้อ องค์กรของคุณ เมื่อนับรวมองค์กรที่ควบคุมองค์กรนี้ ถูกองค์กรนี้ควบคุม หรืออยู่ภายใต้การควบคุมเดียวกัน ต้องมีสัญญาอนุญาตเชิงพาณิชย์สำหรับ
การใช้ CodeGraff ทุกรูปแบบ (รวมถึงบนเครื่อง คลาวด์ CI และเครือข่ายของตนเอง) หากเข้า
เงื่อนไข**ข้อใดข้อหนึ่ง**ต่อไปนี้

- ระดมทุนจากนักลงทุนหรือผู้ให้กู้รวมกันเกิน **500,000 ดอลลาร์สหรัฐ**
- มูลค่าทรัพย์สินสุทธิหรือมูลค่าประเมินล่าสุดเกิน **500,000 ดอลลาร์สหรัฐ**
- รายได้รวมในปีบัญชีล่าสุด หรือในช่วง 12 เดือนใดก็ตาม เกิน
  **100,000 ดอลลาร์สหรัฐ**

บริษัทที่เข้าเงื่อนไขข้อใดข้อหนึ่งต้องติดต่อเราภายใน 5 วันทำการ บุคคลธรรมดาใช้ CodeGraff ภายใต้ AGPL เสมอ ไม่ว่าจะมีรายได้เท่าใด เช่นเดียวกับองค์กรที่ไม่เข้าเงื่อนไข
ข้อใดเลย เวอร์ชันจนถึง v0.2.108 ยังคงใช้สัญญาอนุญาตที่มาพร้อมตอนเผยแพร่ หากไม่แน่ใจ
ให้ถือว่าคุณเข้าเงื่อนไขและติดต่อ [rach@standardharness.com](mailto:rach@standardharness.com)
