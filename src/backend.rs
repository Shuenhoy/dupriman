//! CUPS backend main flow.
//!
//! Called by cupsd as: `dupriman <job-id> <user> <title> <copies> <options> [file]`
//! When `file` is omitted, reads print data from stdin.
//!
//! Flow:
//! 1. Simplex -> forward directly to the real printer
//! 2. Duplex -> split odd/even pages -> print all fronts (all copies)
//!    -> wait for physical completion -> request user confirmation
//!    -> print all backs
//!
//! CUPS backend exit codes: 0 = success, 1 = failure, 5 = cancel current job
//! (stderr goes to /var/log/cups/error_log).

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::Duration;

use crate::config::Config;
use crate::options::{self, DuplexMode};
use crate::pdf;
use crate::print;
use crate::prompt_proto::{self, PromptRequest, WaitOutcome};

pub struct BackendArgs {
    pub job_id: String,
    pub user: String,
    pub title: String,
    pub copies: u32,
    pub options: String,
    pub file: Option<PathBuf>,
}

impl BackendArgs {
    /// Parse CUPS backend arguments (excluding argv[0])
    pub fn from_cups_args(args: &[String]) -> Result<Self> {
        if args.len() < 5 {
            bail!(
                "Insufficient CUPS backend arguments (expected 5 or 6, got {})",
                args.len()
            );
        }
        Ok(Self {
            job_id: args[0].clone(),
            user: args[1].clone(),
            title: args[2].clone(),
            copies: args[3].parse().context("copies is not a number")?,
            options: args[4].clone(),
            file: args.get(5).map(PathBuf::from),
        })
    }
}

fn log(msg: &str) {
    // CUPS backend stderr goes to /var/log/cups/error_log
    eprintln!("INFO: [dupriman] {msg}");
}

enum JobOutcome {
    Completed,
    Cancelled(String),
}

pub fn run(cfg: &Config, args: BackendArgs) -> i32 {
    match run_inner(cfg, &args) {
        Ok(JobOutcome::Completed) => {
            log(&cfg.prompt.cli("cli_job_completed"));
            0
        }
        Ok(JobOutcome::Cancelled(message)) => {
            // A generic failure can stop the queue and replay the fronts on resume.
            log(&message);
            5 // CUPS_BACKEND_CANCEL
        }
        Err(e) => {
            eprintln!("ERROR: [dupriman] {e:#}");
            1
        }
    }
}

fn run_inner(cfg: &Config, args: &BackendArgs) -> Result<JobOutcome> {
    log(&format!(
        "Job #{} user={} title={:?} copies={} options={:?}",
        args.job_id, args.user, args.title, args.copies, args.options
    ));

    fs::create_dir_all(&cfg.paths.spool_dir).with_context(|| {
        format!(
            "Cannot create spool directory {}",
            cfg.paths.spool_dir.display()
        )
    })?;

    // 读取输入（文件参数或 stdin）
    let mut input = match &args.file {
        Some(f) => f.clone(),
        None => {
            let tmp = cfg
                .paths
                .spool_dir
                .join(format!("job-{}-input.pdf", args.job_id));
            let mut data = Vec::new();
            io::stdin()
                .read_to_end(&mut data)
                .context(cfg.prompt.cli("backend_stdin_read_failed"))?;
            fs::write(&tmp, data)?;
            tmp
        }
    };
    let _guard = TempGuard::new(cfg, &input, args.file.is_none());

    let mut total = pdf::page_count(&input).context(
        "Cannot parse input as PDF. The virtual printer only accepts PDF (print via CUPS queue, do not send other formats directly)",
    )?;
    if total == 0 {
        bail!("Document has no pages");
    }

    let opts = options::parse(&args.options);

    // 有些打印路径下 CUPS 没在滤波器链里处理 `page-ranges`，会把它原样传给
    // 后端；此时输入仍是整份文档，需要我们按所选页抽取。
    let range = extract_page_range(cfg, args, &input, total, &opts)?;
    let range_applied = range.is_some();
    if let Some((ranged, selected)) = range {
        log(&format!(
            "Page range {}: keeping {selected} of {total} pages (CUPS passed the whole document through)",
            opts.get("page-ranges").unwrap_or_default()
        ));
        input = ranged;
        total = selected;
    }
    let _range_guard = TempGuard::new(cfg, &input, range_applied);

    // 我们自己抽过页时，输入的份数关系已经不可靠：按普通单块处理，
    // 让 lp 负责打印 copies 份。
    let plan = if range_applied {
        CopyPlan {
            per_copy: total,
            blocks: 1,
            submit: args.copies.max(1),
        }
    } else {
        copy_plan(total, args.copies)
    };
    log(&format!(
        "Total {total} pages, mode: {}, {} block(s) of {} pages, requesting {} copies per submission",
        cfg.prompt.cli(match opts.mode {
            DuplexMode::Simplex => "duplex_simplex",
            DuplexMode::LongEdge => "duplex_long_edge",
            DuplexMode::ShortEdge => "duplex_short_edge",
        }),
        plan.blocks,
        plan.per_copy,
        plan.submit
    ));

    let mut forward: Vec<(String, String)> = cfg
        .print
        .forward_options
        .iter()
        .filter_map(|k| opts.get(k).map(|v| (k.clone(), v.to_string())))
        .collect();
    forward.push(("sides".into(), "one-sided".into()));

    match opts.mode {
        DuplexMode::Simplex => {
            print_and_wait(cfg, args, &input, "", &forward, plan)?;
            Ok(JobOutcome::Completed)
        }
        mode => run_duplex(cfg, args, &input, plan, mode, &forward),
    }
}

/// 一次提交要打印的份数安排。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CopyPlan {
    /// 每份的页数
    per_copy: u32,
    /// 输入 PDF 里已经包含的份数（CUPS 复制好的）
    blocks: u32,
    /// 还需要让 lp 复制的份数
    submit: u32,
}

/// CUPS expands a job into `copies` copies of the document *before* the backend
/// runs: its PDF filter (pdftopdf) duplicates every page, which is why the PPD's
/// `cupsManualCopies` does not help here.  Treating that expanded file as a
/// single copy and also handing `-n copies` to `lp` multiplies the job twice —
/// a five-copy job printed twenty-five copies and looked like it would never
/// stop.
///
/// A total that copies does not divide is assumed not to have been expanded,
/// which keeps manual-copies CUPS setups working.
fn copy_plan(total: u32, copies: u32) -> CopyPlan {
    let copies = copies.max(1);
    if copies > 1 && total.is_multiple_of(copies) {
        CopyPlan {
            per_copy: total / copies,
            blocks: copies,
            submit: 1,
        }
    } else {
        CopyPlan {
            per_copy: total,
            blocks: 1,
            submit: copies,
        }
    }
}

/// 解析 CUPS 的 `page-ranges`（形如 `1-2`、`1,3,5`、`2-4,7`），
/// 返回按升序去重、并裁剪到文档页数以内的页码列表。
/// 语法无法理解时返回 `None`（交给 CUPS 处理，不要自行猜测）。
fn parse_page_ranges(spec: &str, total: u32) -> Option<Vec<u32>> {
    let mut pages = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (start, end) = match part.split_once('-') {
            Some((a, b)) => (a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?),
            None => {
                let page = part.parse::<u32>().ok()?;
                (page, page)
            }
        };
        if start == 0 || end < start {
            return None;
        }
        for page in start..=end.min(total) {
            pages.push(page);
        }
    }
    if pages.is_empty() {
        return Some(pages);
    }
    pages.sort_unstable();
    pages.dedup();
    Some(pages)
}

/// 是否需要我们在后端自行应用页码范围。
///
/// 输入页数正好等于所选页数（CUPS 已裁剪）或所选页数 × 份数
/// （CUPS 已裁剪并按份复制）时，说明 CUPS 已经处理过；否则说明
/// 文档仍是完整的，需要我们自己抽取。
fn range_needs_extraction(total: u32, selected: usize, copies: u32) -> bool {
    let copies = copies.max(1) as usize;
    total as usize != selected && total as usize != selected.saturating_mul(copies)
}

/// CUPS 通常会在滤波器链里应用 `page-ranges`（pdftopdf），但本队列的 PPD
/// 声明了 PDF 直通，某些打印路径会把选项原样交给后端、文档却未裁剪。
/// 只有在输入明显还包含未选中的页面时才自己抽取，避免重复应用。
fn extract_page_range(
    cfg: &Config,
    args: &BackendArgs,
    input: &std::path::Path,
    total: u32,
    opts: &options::JobOptions,
) -> Result<Option<(PathBuf, u32)>> {
    let Some(spec) = opts.get("page-ranges") else {
        return Ok(None);
    };
    let Some(pages) = parse_page_ranges(spec, total) else {
        return Ok(None);
    };
    if pages.is_empty() {
        bail!("Page range \"{spec}\" selects no pages of a {total} page document");
    }
    let copies = args.copies.max(1);
    if !range_needs_extraction(total, pages.len(), copies) {
        return Ok(None);
    }

    let ranged = cfg
        .paths
        .spool_dir
        .join(format!("job-{}-range.pdf", args.job_id));
    pdf::extract(input, &pages, &ranged)?;
    Ok(Some((ranged, pages.len() as u32)))
}

fn run_duplex(
    cfg: &Config,
    args: &BackendArgs,
    input: &std::path::Path,
    plan: CopyPlan,
    mode: DuplexMode,
    forward: &[(String, String)],
) -> Result<JobOutcome> {
    let per_copy = plan.per_copy;
    let copies_in_file = plan.blocks;
    let odds = pdf::odd_pages(per_copy);
    let (even_order, even_rotate) = cfg.duplex.for_mode(mode);
    let evens = pdf::even_pages(per_copy, even_order);

    // Single page has no back side, treat as simplex
    if evens.is_empty() {
        log(&cfg.prompt.cli("cli_single_page"));
        print_and_wait(cfg, args, input, "", forward, plan)?;
        return Ok(JobOutcome::Completed);
    }

    let odd_pdf = cfg
        .paths
        .spool_dir
        .join(format!("job-{}-front.pdf", args.job_id));
    let blank_pdf = cfg
        .paths
        .spool_dir
        .join(format!("job-{}-blank.pdf", args.job_id));
    let merged = cfg
        .paths
        .spool_dir
        .join(format!("job-{}-back-full.pdf", args.job_id));
    let _guard = TempGuard::new(cfg, &odd_pdf, true);
    let _guard3 = TempGuard::new(cfg, &blank_pdf, true);
    let _guard4 = TempGuard::new(cfg, &merged, true);

    // Fronts: the odd pages of every copy already present in the input.
    let front_pages = pdf::repeat_for_copies(&odds, per_copy, copies_in_file);
    pdf::extract(input, &front_pages, &odd_pdf)?;
    log(&cfg.prompt.cli_fmt(
        "cli_printing_fronts",
        &[
            ("pages", &odds.len().to_string()),
            ("copies", &args.copies.to_string()),
        ],
    ));
    print_and_wait(cfg, args, &odd_pdf, " (front)", forward, plan)?;

    // Prompt for confirmation
    let has_blank = per_copy % 2 == 1;
    let back_pages = evens.len() * copies_in_file as usize;
    if cfg.prompt.enabled {
        let detail = cfg.prompt.resolved_detail(
            &args.job_id,
            &args.title,
            per_copy,
            args.copies,
            back_pages,
            if has_blank { copies_in_file } else { 0 },
        );
        match request_confirmation(cfg, args, &detail)? {
            WaitOutcome::Confirmed => log(&cfg.prompt.cli("cli_user_confirmed")),
            WaitOutcome::Declined(reason) => {
                return Ok(JobOutcome::Cancelled(
                    cfg.prompt
                        .cli_fmt("backend_user_cancelled", &[("reason", &reason)]),
                ));
            }
            WaitOutcome::Timeout => {
                return Ok(JobOutcome::Cancelled(cfg.prompt.cli("backend_timeout")));
            }
        }
    } else {
        log(&cfg.prompt.cli("cli_prompt_disabled"));
    }

    // Backs: even pages, rotated/reordered as configured.  Copies are stacked in
    // the output tray, so the back sheets have to come out in the reverse of the
    // order the fronts were laid down — including the copy order.
    let mut parts: Vec<PathBuf> = Vec::new();
    let mut part_guards: Vec<TempGuard> = Vec::new();
    if has_blank {
        pdf::blank_page(&blank_pdf)?;
    }
    for copy in (0..copies_in_file).rev() {
        if has_blank {
            // Odd-page document: one blank sheet per copy so every sheet of the
            // copy goes through the back-side pass and can be collected at once.
            parts.push(blank_pdf.clone());
        }
        let base = copy * per_copy;
        let pages: Vec<u32> = evens.iter().map(|p| p + base).collect();
        let part = if copies_in_file == 1 {
            merged.clone()
        } else {
            let p = cfg
                .paths
                .spool_dir
                .join(format!("job-{}-back-{}.pdf", args.job_id, copy));
            part_guards.push(TempGuard::new(cfg, &p, true));
            p
        };
        pdf::extract(input, &pages, &part)?;
        parts.push(part);
    }
    let back_pdf = if parts.len() == 1 {
        parts.remove(0)
    } else {
        pdf::concat(&parts, &merged)?;
        merged.clone()
    };
    pdf::rotate_all(&back_pdf, even_rotate)?;
    let key = if has_blank {
        "cli_printing_backs_blank"
    } else {
        "cli_printing_backs"
    };
    log(&cfg.prompt.cli_fmt(
        key,
        &[
            ("pages", &evens.len().to_string()),
            ("copies", &args.copies.to_string()),
        ],
    ));
    print_and_wait(cfg, args, &back_pdf, " (back)", forward, plan)?;
    Ok(JobOutcome::Completed)
}

fn request_confirmation(cfg: &Config, args: &BackendArgs, detail: &str) -> Result<WaitOutcome> {
    if !cfg
        .prompt
        .allowed_users
        .iter()
        .any(|user| user == &args.user)
    {
        bail!(
            "CUPS user {:?} is not listed in prompt.allowed_users; refusing to print backs",
            args.user
        );
    }
    let id = prompt_proto::make_request_id(&args.job_id)?;
    let req = PromptRequest {
        id: id.clone(),
        capability: prompt_proto::random_token()?,
        job_id: args.job_id.clone(),
        user: args.user.clone(),
        title: args.title.clone(),
        detail: detail.to_string(),
        // Lets the prompt skip requests whose backend CUPS has already killed.
        pid: std::process::id(),
    };
    log(&cfg.prompt.cli("cli_waiting_confirmation"));
    let (state, identity) =
        prompt_proto::send_request(&cfg.paths.state_dir, &req, &cfg.paths.backend_user)?;
    let timeout =
        (cfg.prompt.timeout_secs > 0).then(|| Duration::from_secs(cfg.prompt.timeout_secs));
    prompt_proto::wait_response(
        &state,
        &id,
        &req.capability,
        identity,
        timeout,
        Duration::from_millis(500),
    )
}

/// 提交作业并等待真实打印完成。
///
/// 若 `cfg.printer.real` 为特殊值 `"save-pdf"`，则不调用真实打印机，
/// 而是把子作业 PDF 复制到 `spool_dir/saved/` 并立即视为完成——
/// 用于测试/调试，不消耗纸张。
fn print_and_wait(
    cfg: &Config,
    args: &BackendArgs,
    file: &std::path::Path,
    suffix: &str,
    forward: &[(String, String)],
    plan: CopyPlan,
) -> Result<()> {
    let title = format!("{}{}", args.title, suffix);
    let total = plan.per_copy;
    let submit_copies = plan.submit;

    // Test mode: save PDF instead of printing
    if cfg.printer.real == "save-pdf" {
        let out_dir = cfg.paths.spool_dir.join("saved");
        fs::create_dir_all(&out_dir)
            .with_context(|| format!("Cannot create save directory {}", out_dir.display()))?;
        let dest = out_dir.join(format!(
            "job-{}{}-{}.pdf",
            args.job_id,
            suffix.replace([' ', '(', ')'], "-"),
            submit_copies
        ));
        fs::copy(file, &dest).with_context(|| format!("Cannot save PDF to {}", dest.display()))?;
        log(&cfg.prompt.cli_fmt(
            "cli_saved_test",
            &[
                ("path", &dest.display().to_string()),
                ("total", &total.to_string()),
            ],
        ));
        return Ok(());
    }

    let job = print::submit(&cfg.printer.real, &title, submit_copies, forward, file)?;
    log(&cfg.prompt.cli_fmt(
        "cli_submitted",
        &[
            ("printer", &cfg.printer.real),
            ("job", &job),
            ("total", &total.to_string()),
        ],
    ));
    let ok = print::wait_done(
        &cfg.printer.real,
        &job,
        Duration::from_secs(cfg.print.job_timeout_secs),
        Duration::from_millis(cfg.print.poll_interval_ms),
    )?;
    if !ok {
        print::cancel(&job).ok();
        bail!(
            cfg.prompt
                .cli_fmt("backend_print_timeout", &[("job", &job)])
        );
    }
    Ok(())
}

/// 临时文件清理守卫（keep_temp 时不删）
struct TempGuard<'a> {
    cfg: &'a Config,
    path: PathBuf,
    owned: bool,
}

impl<'a> TempGuard<'a> {
    fn new(cfg: &'a Config, path: &std::path::Path, owned: bool) -> Self {
        Self {
            cfg,
            path: path.to_path_buf(),
            owned,
        }
    }
}

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        if self.owned && !self.cfg.print.keep_temp {
            fs::remove_file(&self.path).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cups_args_parse() {
        let args: Vec<String> = [
            "12",
            "alice",
            "报告",
            "2",
            "Duplex=DuplexNoTumble",
            "/tmp/f.pdf",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = BackendArgs::from_cups_args(&args).unwrap();
        assert_eq!(parsed.job_id, "12");
        assert_eq!(parsed.copies, 2);
        assert!(parsed.file.is_some());

        let nofile: Vec<String> = ["12", "alice", "报告", "1", ""]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(BackendArgs::from_cups_args(&nofile).unwrap().file.is_none());
        assert!(BackendArgs::from_cups_args(&nofile[..3]).is_err());
    }

    #[test]
    fn copies_already_expanded_by_cups() {
        fn plan(total: u32, copies: u32) -> (u32, u32, u32) {
            let p = copy_plan(total, copies);
            (p.per_copy, p.blocks, p.submit)
        }
        // pdftopdf duplicates every page `copies` times before the backend runs,
        // so a 5-copy job of an 11 page document arrives as 55 pages.
        assert_eq!(plan(55, 5), (11, 5, 1));
        assert_eq!(plan(14, 2), (7, 2, 1));
        // Not divisible: assume CUPS left the document alone and ask lp instead.
        assert_eq!(plan(11, 5), (11, 1, 5));
        // Single copy, nothing to expand.
        assert_eq!(plan(11, 1), (11, 1, 1));
        // Defensive: zero copies behaves like one.
        assert_eq!(plan(11, 0), (11, 1, 1));
    }

    #[test]
    fn page_ranges_are_parsed_like_cups() {
        assert_eq!(parse_page_ranges("1-2", 6).unwrap(), vec![1, 2]);
        assert_eq!(parse_page_ranges("1,3,5", 6).unwrap(), vec![1, 3, 5]);
        assert_eq!(parse_page_ranges("2-4,7", 10).unwrap(), vec![2, 3, 4, 7]);
        // Pages past the end of the document are dropped, like CUPS does.
        assert_eq!(parse_page_ranges("5-100", 6).unwrap(), vec![5, 6]);
        assert!(parse_page_ranges("0-2", 6).is_none());
        assert!(parse_page_ranges("4-2", 6).is_none());
        assert!(parse_page_ranges("abc", 6).is_none());
    }

    #[test]
    fn range_is_only_applied_when_cups_left_the_document_whole() {
        // 6 page document, range 1-2, one copy: nothing was filtered.
        assert!(range_needs_extraction(6, 2, 1));
        // CUPS already reduced the job to the two selected pages.
        assert!(!range_needs_extraction(2, 2, 1));
        // CUPS reduced the job and duplicated it three times.
        assert!(!range_needs_extraction(6, 2, 3));
        // 10 page document, range 1-2, three copies: still the full document.
        assert!(range_needs_extraction(10, 2, 3));
    }

    #[test]
    fn every_copy_gets_its_own_odd_and_even_pages() {
        // 4 pages per copy, 3 copies -> fronts 1,3 of each copy, backs 4,2 of
        // each copy.  The back list is later walked in reverse copy order.
        let odds = crate::pdf::odd_pages(4);
        let evens = crate::pdf::even_pages(4, crate::config::EvenOrder::Reverse);
        assert_eq!(
            crate::pdf::repeat_for_copies(&odds, 4, 3),
            vec![1, 3, 5, 7, 9, 11]
        );
        assert_eq!(
            crate::pdf::repeat_for_copies(&evens, 4, 3),
            vec![4, 2, 8, 6, 12, 10]
        );
    }
}
