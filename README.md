# bili-dl

一个轻量的 B站音频下载器，Rust 写的，既是命令行工具也是库。

- 粘贴整段分享文字就行，会自己找出里面的链接：b23.tv 短链接、bilibili.com 链接、BV 号、av 号都认。
- 没有链接就当关键词搜索。
- 只下载音轨（DASH 的 m4a，通常是 192K AAC），不下载视频。
- 自动写入标题、UP主、封面；下载断了会续传，并换备用地址重试。
- 依赖很少：reqwest（rustls）、tokio、serde_json、regex、md-5；写标签用 lofty（可以关掉）。

## 命令行

```bash
cargo install --git https://github.com/xiehuanyi/bili-dl
```

```bash
bili-dl "【4K修复】晴天 https://b23.tv/xxxxxxx"
```

```bash
bili-dl BV1GJ411x7h7 -o ~/Music/B站
```

```bash
bili-dl 周杰伦 晴天
```

最后一种会列出前 10 个搜索结果让你选；加 `--pick 1` 可以直接下第一个。

| 选项 | 作用 |
| --- | --- |
| `-o, --out <文件夹>` | 保存位置，默认当前文件夹 |
| `-p, --page <N>` / `-a, --all` | 多P视频：下第 N P / 下全部 |
| `-s, --search` | 不找链接，直接当关键词搜索 |
| `--pick <N>` | 搜索时直接下第 N 个结果 |
| `--lossless` | 有无损音轨时下无损（游客通常拿不到） |
| `--no-tags` | 不写标签 |
| `-f, --force` | 文件已存在也重新下载 |
| `-i, --info` | 只显示视频信息和可用音轨 |

文件名是 `UP主 - 标题.m4a`，多P视频是 `UP主 - 标题 (P2 分P名).m4a`。

## 作为库

```toml
[dependencies]
bili-dl = { git = "https://github.com/xiehuanyi/bili-dl", default-features = false, features = ["tags"] }
```

```rust
let bili = bili_dl::Bili::new()?;

// 分享文字 → 视频
if let Some((id, page)) = bili.resolve(text).await? {
    let video = bili.video(&id).await?;
    let part = video.page(page).unwrap();
    let saved = bili.save(&video, part, dir, &Default::default(), |done, total| {}).await?;
}

// 搜索
let results = bili.search("晴天", 1).await?;
```

可以单独用的部分：`bili_dl::find(text)`（只做离线的链接识别）、`Bili::audio(bvid, cid)`（列出全部音轨）、`Bili::download(stream, path, progress)`。

Features：
- `cli`（默认开）：命令行工具。
- `tags`（默认开）：写标签。

## 说明

- 以未登录游客的身份访问 B站网页接口，能拿到的就是未登录时网页能播放的音轨。
- 大会员、付费、充电专属、地区限制的内容不在范围内。
- 下载的内容请仅用于个人欣赏，尊重版权和 UP 主。
- B站接口会变，也可能触发风控（错误码 -412 / -352），遇到时过一会儿再试。

## License

Apache-2.0
