//! bili-dl: download the audio of a Bilibili video.

use anyhow::{anyhow, bail, Context};
use bili_dl::{Bili, Page, SaveOptions, VideoId};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

const HELP: &str = "\
bili-dl — 下载 B站视频的音频

用法：
  bili-dl <链接 / 分享文字 / BV号 / 关键词> [选项]

  文字里有 B站链接就下载那个视频（b23.tv 短链接、BV号、av号都认）；
  没有就当关键词搜索，列出结果让你选。

选项：
  -o, --out <文件夹>   保存到哪里（默认当前文件夹）
  -p, --page <N>       多P视频下第 N P（默认链接里的那P，或第 1 P）
  -a, --all            多P视频下全部分P
  -s, --search         不找链接，直接当关键词搜索
      --pick <N>       搜索时直接下第 N 个结果
      --lossless       有无损音轨就下无损（游客一般拿不到）
      --no-tags        不往文件里写标题、UP主、封面
  -f, --force          文件已经在了也重新下
  -i, --info           只看视频信息和可用音轨，不下载
  -h, --help           显示这段帮助

例子：
  bili-dl \"【晴天】 https://b23.tv/xxxxxxx\"
  bili-dl BV1GJ411x7h7 -o ~/Music/B站
  bili-dl 周杰伦 晴天 --pick 1
";

struct Args {
    query: String,
    out: PathBuf,
    page: Option<u32>,
    all: bool,
    search: bool,
    pick: Option<usize>,
    lossless: bool,
    tags: bool,
    force: bool,
    info: bool,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut a = Args {
        query: String::new(),
        out: PathBuf::from("."),
        page: None,
        all: false,
        search: false,
        pick: None,
        lossless: false,
        tags: true,
        force: false,
        info: false,
    };
    let mut words = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} 后面要跟一个值"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "-o" | "--out" => a.out = expand_home(&value(&arg)?),
            "-p" | "--page" => a.page = Some(value(&arg)?.parse().map_err(|_| "--page 要一个数字".to_string())?),
            "--pick" => a.pick = Some(value(&arg)?.parse().map_err(|_| "--pick 要一个数字".to_string())?),
            "-a" | "--all" => a.all = true,
            "-s" | "--search" => a.search = true,
            "--lossless" => a.lossless = true,
            "--no-tags" => a.tags = false,
            "-f" | "--force" => a.force = true,
            "-i" | "--info" => a.info = true,
            s if s.starts_with('-')
                && s.len() > 1
                && !s.starts_with("--")
                && s[1..].chars().all(|c| c.is_ascii_alphabetic()) =>
            {
                return Err(format!("不认识的选项 {s}"));
            }
            s if s.starts_with("--") => return Err(format!("不认识的选项 {s}")),
            _ => words.push(arg),
        }
    }
    a.query = words.join(" ").trim().to_string();
    if a.query.is_empty() {
        return Ok(None);
    }
    Ok(Some(a))
}

fn expand_home(p: &str) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match (p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")), home) {
        (Some(rest), Some(h)) => PathBuf::from(h).join(rest),
        _ if p == "~" => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| p.into()),
        _ => PathBuf::from(p),
    }
}

fn clock(secs: u32) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

fn count(n: u64) -> String {
    match n {
        n if n >= 100_000_000 => format!("{:.1}亿", n as f64 / 1e8),
        n if n >= 10_000 => format!("{:.1}万", n as f64 / 1e4),
        n => n.to_string(),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("{e}\n用 bili-dl --help 看用法");
            return ExitCode::from(2);
        }
    };
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("出错了：{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(a: Args) -> anyhow::Result<()> {
    let bili = Bili::new()?;
    let found = if a.search { None } else { bili.resolve(&a.query).await? };
    let (id, link_page) = match found {
        Some(f) => f,
        None => (choose(&bili, &a).await?, None),
    };
    let video = bili.video(&id).await?;
    println!("{}  —  {}  [{}，{}]", video.title, video.owner, video.bvid, clock(video.duration));

    let multi = video.pages.len() > 1;
    let pages: Vec<&Page> = if a.all || (a.info && a.page.is_none() && link_page.is_none()) {
        video.pages.iter().collect()
    } else {
        let n = a.page.or(link_page);
        let p = video.page(n).ok_or_else(|| anyhow!("没有第 {} P（一共 {} P）", n.unwrap_or(1), video.pages.len()))?;
        if multi && n.is_none() {
            eprintln!("（这是 {} P 的视频，默认只下第 1 P；--all 下全部，--page N 选一P）", video.pages.len());
        }
        vec![p]
    };

    if a.info {
        for p in pages {
            println!("P{} {}  {}", p.page, p.part, clock(p.duration));
            for s in bili.audio(&video.bvid, p.cid).await? {
                println!("    {:<12} {:>5} kbps  {}", s.label(), s.bandwidth / 1000, s.codecs);
            }
        }
        return Ok(());
    }

    let opts = SaveOptions { lossless: a.lossless, tags: a.tags, overwrite: a.force };
    let tty = std::io::stderr().is_terminal();
    let mut failed = 0;
    for p in pages {
        if multi {
            println!("P{} {}", p.page, p.part);
        }
        let mut shown = u64::MAX;
        let r = bili
            .save(&video, p, &a.out, &opts, |done, total| {
                let Some(total) = total.filter(|_| tty) else { return };
                let pct = done * 100 / total.max(1);
                if pct != shown {
                    shown = pct;
                    eprint!("\r  {pct:>3}%  {:.1} / {:.1} MB", done as f64 / 1e6, total as f64 / 1e6);
                }
            })
            .await;
        if tty && shown != u64::MAX {
            eprint!("\r\x1b[K");
        }
        match r {
            Ok(s) if s.existed => println!("  已经有了：{}", s.path.display()),
            Ok(s) => {
                println!("  已保存（{}）：{}", s.quality.unwrap_or_default(), s.path.display());
                if let Some(e) = s.tag_error {
                    eprintln!("  标签没写上：{e}");
                }
            }
            Err(e) => {
                failed += 1;
                eprintln!("  失败：{e:#}");
            }
        }
    }
    if failed > 0 {
        bail!("有 {failed} 个没下载成功");
    }
    Ok(())
}

/// Searches `a.query` and returns the video picked (by --pick or by asking).
async fn choose(bili: &Bili, a: &Args) -> anyhow::Result<VideoId> {
    let res = bili.search(&a.query, 1).await?;
    if res.items.is_empty() {
        bail!("没搜到「{}」", a.query);
    }
    if let Some(n) = a.pick {
        let it = res.items.get(n.wrapping_sub(1)).ok_or_else(|| anyhow!("只有 {} 个结果", res.items.len()))?;
        return Ok(VideoId::Bv(it.bvid.clone()));
    }
    let shown = &res.items[..res.items.len().min(10)];
    for (i, it) in shown.iter().enumerate() {
        println!("{:>2}. {}  —  {}  ({}，{}播放)", i + 1, it.title, it.author, clock(it.duration), count(it.play));
    }
    if !std::io::stdin().is_terminal() {
        bail!("加 --pick N 选一个");
    }
    print!("下载第几个？（直接回车取消）");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).context("读不到输入")?;
    let line = line.trim();
    if line.is_empty() {
        bail!("取消了");
    }
    let n: usize = line.parse().map_err(|_| anyhow!("要输入一个数字"))?;
    let it = shown.get(n.wrapping_sub(1)).ok_or_else(|| anyhow!("没有第 {n} 个"))?;
    Ok(VideoId::Bv(it.bvid.clone()))
}
