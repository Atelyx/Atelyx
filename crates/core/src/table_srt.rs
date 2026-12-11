//! `.atb` 表格与 SRT 字幕互转：导出按行时长累加生成时间码，导入解析字幕回填行
//! （条目之间的空隙用空文案行保节奏）。

use std::path::Path;

use crate::vault::{TableField, TableFile, TableRow};

/// 时长显示单位：表格时长字段的值以秒存储，字幕时间码按毫秒落地。
const MS_PER_SEC: f64 = 1000.0;
const MS_PER_MIN: u64 = 60_000;
const MS_PER_HOUR: u64 = 3_600_000;

/// 文案列预选的列名关键词（小写比较；命中靠前者优先，其次取第一个文案字段）。
const TEXT_NAME_HINTS: [&str; 7] = ["台词", "字幕", "文案", "文本", "内容", "caption", "subtitle"];

/// 一条字幕：时间码为绝对毫秒，文案已整理成 SRT 多行形态。
#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// 生成结果；`skipped` = 有文案但时长不可用（缺失 / 非正数 / 取整为 0）的行数。
#[derive(Clone, Debug, PartialEq)]
pub struct SrtBuild {
    pub cues: Vec<Cue>,
    pub skipped: usize,
}

/// 弹窗预览：只算不写盘。
#[derive(Clone, Debug, PartialEq)]
pub struct SrtPreview {
    pub cues: usize,
    pub skipped: usize,
    pub first_ms: u64,
    pub end_ms: u64,
}

/// 写盘结果（条数 + 跳过行数，供通知展示）。
#[derive(Clone, Debug, PartialEq)]
pub struct SrtExport {
    pub cues: usize,
    pub skipped: usize,
}

/// 文案列候选：文本与 AI 字段（AI 字段输出长文本，同样是可读文案）。
pub fn text_field_candidates(table: &TableFile) -> Vec<&TableField> {
    table.fields.iter().filter(|f| matches!(f.field_type.as_str(), "text" | "ai")).collect()
}

/// 时长列候选：只认 duration 字段（number 单位不明，不混进来）。
pub fn duration_field_candidates(table: &TableFile) -> Vec<&TableField> {
    table.fields.iter().filter(|f| f.field_type == "duration").collect()
}

/// 文案列预选：列名命中关键词者优先，否则第一个文案字段；无候选返回 None。
pub fn pick_default_text_field(table: &TableFile) -> Option<String> {
    let candidates = text_field_candidates(table);
    for hint in TEXT_NAME_HINTS {
        if let Some(f) = candidates.iter().find(|f| f.name.to_lowercase().contains(hint)) {
            return Some(f.id.clone());
        }
    }
    candidates.first().map(|f| f.id.clone())
}

/// 时长列预选：第一个 duration 字段。
pub fn pick_default_duration_field(table: &TableFile) -> Option<String> {
    duration_field_candidates(table).first().map(|f| f.id.clone())
}

/// 时间码（毫秒）格式化：固定 `HH:MM:SS,mmm`，小时超两位自然进位。
pub fn format_timecode(ms: u64) -> String {
    let (h, rest) = (ms / MS_PER_HOUR, ms % MS_PER_HOUR);
    let (m, rest) = (rest / MS_PER_MIN, rest % MS_PER_MIN);
    let (s, milli) = (rest / 1000, rest % 1000);
    format!("{h:02}:{m:02}:{s:02},{milli:03}")
}

/// 解析用户输入的时间码为毫秒：接受 `HH:MM:SS,mmm` / `.`、`MM:SS`、纯秒数（可小数），空串按 0。
/// 负值、非数字、段数超额一律拒绝并回可读原因。
pub fn parse_timecode(text: &str) -> Result<u64, String> {
    let raw = text.trim();
    if raw.is_empty() {
        return Ok(0);
    }
    if raw.starts_with('-') {
        return Err("时间不能为负".to_string());
    }
    if !raw.contains(':') {
        return seconds_to_ms(raw);
    }
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() > 3 {
        return Err("时间格式应为 时:分:秒,毫秒".to_string());
    }
    let (hours, minutes, (secs, milli)) = match parts.len() {
        3 => (parse_int(parts[0])?, parse_int(parts[1])?, split_seconds(parts[2])?),
        2 => (0, parse_int(parts[0])?, split_seconds(parts[1])?),
        _ => unreachable!("冒号分段只可能是两段或三段"),
    };
    hours
        .checked_mul(MS_PER_HOUR)
        .and_then(|v| minutes.checked_mul(MS_PER_MIN).and_then(|mv| v.checked_add(mv)))
        .and_then(|v| v.checked_add(secs).and_then(|v| v.checked_add(milli)))
        .ok_or_else(|| "时间超出范围".to_string())
}

fn parse_int(s: &str) -> Result<u64, String> {
    let t = s.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err("时间格式应为 时:分:秒,毫秒".to_string());
    }
    t.parse::<u64>().map_err(|_| "时间超出范围".to_string())
}

/// 秒段拆分：`05,500` / `05.5` / `05` → (5000, 500 / 500 / 0)；小数按十进制补零到毫秒。
fn split_seconds(s: &str) -> Result<(u64, u64), String> {
    let t = s.trim();
    let split = t.find(|c| c == '.' || c == ',');
    let (whole, frac) = match split {
        Some(i) => (&t[..i], &t[i + 1..]),
        None => (t, ""),
    };
    let secs = parse_int(whole)?;
    if frac.is_empty() {
        return Ok((secs.checked_mul(1000).ok_or_else(|| "时间超出范围".to_string())?, 0));
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err("毫秒位只能是数字".to_string());
    }
    let mut digits = frac.to_string();
    digits.truncate(3);
    while digits.len() < 3 {
        digits.push('0');
    }
    let milli = digits.parse::<u64>().map_err(|_| "时间超出范围".to_string())?;
    Ok((secs.checked_mul(1000).ok_or_else(|| "时间超出范围".to_string())?, milli))
}

fn seconds_to_ms(s: &str) -> Result<u64, String> {
    let secs = s.trim().parse::<f64>().map_err(|_| "时间格式应为 时:分:秒,毫秒".to_string())?;
    if !secs.is_finite() || secs < 0.0 {
        return Err("时间格式应为 时:分:秒,毫秒".to_string());
    }
    Ok((secs * MS_PER_SEC) as u64)
}

/// 按行顺序生成字幕：起点 = 起始偏移 + 之前所有行时长之和，终点 = 起点 + 本行时长。
/// 文案为空的行不出条目但时长照常推进；时长缺失 / 非正数的行跳过且不推进（不计入 `skipped`
/// 的是「本就无文案」的静默行，只有文案非空却被丢掉的才算跳过）。
pub fn build_cues(
    table: &TableFile,
    text_field: &str,
    duration_field: &str,
    offset_ms: u64,
) -> Result<SrtBuild, String> {
    if !table.fields.iter().any(|f| f.id == text_field) {
        return Err("文案列不存在".to_string());
    }
    if !table.fields.iter().any(|f| f.id == duration_field) {
        return Err("时长列不存在".to_string());
    }
    let mut cursor = offset_ms;
    let mut cues = Vec::new();
    let mut skipped = 0usize;
    for row in &table.rows {
        let duration_ms = row_duration_ms(row, duration_field);
        let text = row_text(row, text_field);
        let start = cursor;
        cursor = cursor.saturating_add(duration_ms);
        if text.is_empty() {
            continue;
        }
        if duration_ms == 0 {
            skipped += 1;
            continue;
        }
        cues.push(Cue { start_ms: start, end_ms: start + duration_ms, text });
    }
    Ok(SrtBuild { cues, skipped })
}

fn row_duration_ms(row: &TableRow, field_id: &str) -> u64 {
    let Some(secs) = row.values.get(field_id).and_then(serde_json::Value::as_f64) else {
        return 0;
    };
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    (secs * MS_PER_SEC).round() as u64
}

/// 单元格文案整理：去首尾空白、丢弃空行（空行会被 SRT 解析成条目分隔），行内换行保留。
fn row_text(row: &TableRow, field_id: &str) -> String {
    row.values.get(field_id).and_then(serde_json::Value::as_str).map(normalize_text).unwrap_or_default()
}

fn normalize_text(raw: &str) -> String {
    let mut out = String::new();
    for line in raw.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

/// SRT 正文：UTF-8、CRLF、编号从 1 连续，每条以空行结尾。
pub fn render_srt(cues: &[Cue]) -> String {
    let mut out = String::new();
    for (i, cue) in cues.iter().enumerate() {
        out.push_str(&(i + 1).to_string());
        out.push_str("\r\n");
        out.push_str(&format_timecode(cue.start_ms));
        out.push_str(" --> ");
        out.push_str(&format_timecode(cue.end_ms));
        out.push_str("\r\n");
        out.push_str(&cue.text.replace('\n', "\r\n"));
        out.push_str("\r\n\r\n");
    }
    out
}

/// 弹窗预览（不写盘）：条数、跳过行数、首条起点与末条终点。
pub fn preview_srt(
    table: &TableFile,
    text_field: &str,
    duration_field: &str,
    offset_text: &str,
) -> Result<SrtPreview, String> {
    let offset = parse_timecode(offset_text)?;
    let build = build_cues(table, text_field, duration_field, offset)?;
    Ok(SrtPreview {
        cues: build.cues.len(),
        skipped: build.skipped,
        first_ms: build.cues.first().map(|c| c.start_ms).unwrap_or(offset),
        end_ms: build.cues.last().map(|c| c.end_ms).unwrap_or(offset),
    })
}

/// 导出 SRT 到目标路径（任意位置可写）；无可用条目返回 Err，不落空文件。
pub fn export_table_srt(
    table: &TableFile,
    text_field: &str,
    duration_field: &str,
    offset_text: &str,
    target: &Path,
) -> Result<SrtExport, String> {
    let offset = parse_timecode(offset_text)?;
    let build = build_cues(table, text_field, duration_field, offset)?;
    if build.cues.is_empty() {
        return Err("没有可导出的字幕（检查文案列与时长列）".to_string());
    }
    std::fs::write(target, render_srt(&build.cues)).map_err(|e| format!("写入失败：{e}"))?;
    Ok(SrtExport { cues: build.cues.len(), skipped: build.skipped })
}

// ===== 导入 =====

/// 解析结果：条目按文件顺序；`skipped` = 认不出时间码 / 文案空 / 时长非正的块数。
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedSrt {
    pub cues: Vec<Cue>,
    pub skipped: usize,
}

/// 导入行计划：字幕文案 + 本行时长（秒）；条目之间的空隙生成空文案占位行。
#[derive(Clone, Debug, PartialEq)]
pub struct SrtImportRow {
    pub text: String,
    pub duration_secs: f64,
}

/// 解析 SRT 文本：容忍 BOM、缺编号、`.` 毫秒分隔、时间码后附加位置参数；
/// 坏块跳过并计数，全部认不出返回 Err（调用方不入表）。
pub fn parse_srt(raw: &str) -> Result<ParsedSrt, String> {
    let text = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    let mut skipped = 0usize;
    let mut block: Vec<&str> = Vec::new();
    // 逐行切块：空行（含只有空白的行）即条目分隔，避免分隔行带空格时两条并成一块
    for line in text.lines().chain(std::iter::once("")) {
        if !line.trim().is_empty() {
            block.push(line);
            continue;
        }
        if block.is_empty() {
            continue;
        }
        match parse_block(&block) {
            Some(cue) => cues.push(cue),
            None => skipped += 1,
        }
        block.clear();
    }
    if cues.is_empty() {
        return Err("文件里没有可识别的字幕条目".to_string());
    }
    Ok(ParsedSrt { cues, skipped })
}

fn parse_block(lines: &[&str]) -> Option<Cue> {
    let at = lines.iter().position(|l| l.contains("-->"))?;
    let (start_ms, end_ms) = parse_time_line(lines[at])?;
    let text = normalize_text(&lines[at + 1..].join("\n"));
    if text.is_empty() || end_ms <= start_ms {
        return None;
    }
    Some(Cue { start_ms, end_ms, text })
}

fn parse_time_line(line: &str) -> Option<(u64, u64)> {
    let (left, right) = line.split_once("-->")?;
    let start = parse_timecode(left.trim()).ok()?;
    // 结束时间码之后可能跟坐标 / 样式参数，只取第一段
    let end = parse_timecode(right.trim().split_whitespace().next()?).ok()?;
    Some((start, end))
}

/// 条目 → 行计划：首条之前的空白不占行；相邻条目之间的空隙插一条空文案占位行，
/// 使再次导出时时间轴与原文件一致（与导出的「空行占时长」口径对应）。
pub fn import_rows(parsed: &ParsedSrt) -> Vec<SrtImportRow> {
    let mut rows = Vec::new();
    let mut prev_end = parsed.cues.first().map(|c| c.start_ms).unwrap_or(0);
    for cue in &parsed.cues {
        if cue.start_ms > prev_end {
            rows.push(SrtImportRow { text: String::new(), duration_secs: (cue.start_ms - prev_end) as f64 / MS_PER_SEC });
        }
        rows.push(SrtImportRow { text: cue.text.clone(), duration_secs: (cue.end_ms - cue.start_ms) as f64 / MS_PER_SEC });
        prev_end = cue.end_ms;
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn field(id: &str, name: &str, field_type: &str) -> TableField {
        TableField {
            id: id.to_string(),
            name: name.to_string(),
            field_type: field_type.to_string(),
            options: None,
            width: None,
            calc_type: None,
            ai: None,
        }
    }

    fn row(id: &str, text: Option<&str>, duration: Option<f64>) -> TableRow {
        let mut values = serde_json::Map::new();
        if let Some(t) = text {
            values.insert("t".to_string(), Value::String(t.to_string()));
        }
        if let Some(d) = duration {
            values.insert("d".to_string(), json!(d));
        }
        TableRow { id: id.to_string(), values, height: None, styles: None, ai: None }
    }

    fn sample(rows: Vec<TableRow>) -> TableFile {
        TableFile {
            schema: String::new(),
            id: "t".to_string(),
            title: "分镜".to_string(),
            fields: vec![field("t", "台词", "text"), field("d", "时长", "duration")],
            rows,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn 时长按行累加并落成时间码() {
        let table = sample(vec![
            row("r1", Some("第一句"), Some(2.5)),
            row("r2", Some("第二句"), Some(3.0)),
            row("r3", Some("第三句"), Some(0.25)),
        ]);
        let build = build_cues(&table, "t", "d", 0).unwrap();
        let spans: Vec<(u64, u64)> = build.cues.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        assert_eq!(spans, vec![(0, 2500), (2500, 5500), (5500, 5750)]);
        assert_eq!(build.skipped, 0);
        let srt = render_srt(&build.cues);
        assert!(srt.starts_with("1\r\n00:00:00,000 --> 00:00:02,500\r\n第一句\r\n\r\n"), "{srt}");
        assert!(srt.contains("2\r\n00:00:02,500 --> 00:00:05,500\r\n第二句\r\n\r\n"), "{srt}");
        assert!(srt.ends_with("3\r\n00:00:05,500 --> 00:00:05,750\r\n第三句\r\n\r\n"), "{srt}");
    }

    #[test]
    fn 空文案行占用时长() {
        let table = sample(vec![
            row("r1", Some("开场"), Some(2.0)),
            row("r2", None, Some(3.0)),
            row("r3", Some(""), Some(1.0)),
            row("r4", Some("后续"), Some(1.0)),
        ]);
        let build = build_cues(&table, "t", "d", 0).unwrap();
        assert_eq!(build.cues.len(), 2);
        assert_eq!(build.cues[1].start_ms, 6000, "静默行 3s + 空文案行 1s 都要推进时间轴");
        assert_eq!(build.skipped, 0, "无文案的行是静默行，不算跳过");
    }

    #[test]
    fn 缺时长或非正数的行跳过且不推进() {
        let table = sample(vec![
            row("r1", Some("缺时长"), None),
            row("r2", Some("零时长"), Some(0.0)),
            row("r3", Some("负时长"), Some(-1.0)),
            row("r4", Some("正常"), Some(2.0)),
        ]);
        let build = build_cues(&table, "t", "d", 0).unwrap();
        assert_eq!(build.cues.len(), 1);
        assert_eq!(build.cues[0].start_ms, 0);
        assert_eq!(build.skipped, 3);
    }

    #[test]
    fn 取整为0毫秒的条目不出但计入跳过() {
        let table = sample(vec![row("r1", Some("极短"), Some(0.0004)), row("r2", Some("正常"), Some(1.0))]);
        let build = build_cues(&table, "t", "d", 0).unwrap();
        assert_eq!(build.cues.len(), 1);
        assert_eq!(build.cues[0].start_ms, 0);
        assert_eq!(build.skipped, 1);
    }

    #[test]
    fn 多行文案保留换行并丢弃空行() {
        let table = sample(vec![row("r1", Some("  第一行 \r\n\r\n 第二行  "), Some(1.0))]);
        let build = build_cues(&table, "t", "d", 0).unwrap();
        assert_eq!(build.cues[0].text, "第一行\n第二行");
        assert!(render_srt(&build.cues).contains("第一行\r\n第二行\r\n"), "SRT 内换行按 CRLF");
    }

    #[test]
    fn 起始偏移整表后移() {
        let table = sample(vec![row("r1", Some("一"), Some(1.0)), row("r2", Some("二"), Some(1.0))]);
        let build = build_cues(&table, "t", "d", 65_500).unwrap();
        assert_eq!(build.cues[0].start_ms, 65_500);
        assert_eq!(format_timecode(build.cues[0].start_ms), "00:01:05,500");
        assert_eq!(format_timecode(build.cues[1].end_ms), "00:01:07,500");
    }

    #[test]
    fn 时间码解析接受常见写法() {
        assert_eq!(parse_timecode("01:02:03,456").unwrap(), 3_723_456);
        assert_eq!(parse_timecode("1:2:3.456").unwrap(), 3_723_456);
        assert_eq!(parse_timecode("0:05").unwrap(), 5000);
        assert_eq!(parse_timecode("75").unwrap(), 75_000);
        assert_eq!(parse_timecode("5.5").unwrap(), 5500);
        assert_eq!(parse_timecode("00:00:05,5").unwrap(), 5500, "小数按十进制补零");
        assert_eq!(parse_timecode("  ").unwrap(), 0);
        assert!(parse_timecode("-1").is_err());
        assert!(parse_timecode("1:2:3:4").is_err());
        assert!(parse_timecode("abc").is_err());
    }

    #[test]
    fn 超过99小时仍合法() {
        assert_eq!(format_timecode(100 * MS_PER_HOUR + 1), "100:00:00,001");
        assert_eq!(parse_timecode("100:00:00,001").unwrap(), 100 * MS_PER_HOUR + 1);
    }

    #[test]
    fn 无可用字幕时不落盘() {
        let table = sample(vec![row("r1", None, Some(1.0))]);
        let target = std::env::temp_dir().join("atelyx-table-srt-empty.srt");
        let _ = std::fs::remove_file(&target);
        let err = export_table_srt(&table, "t", "d", "00:00:00,000", &target).unwrap_err();
        assert!(err.contains("没有可导出的字幕"), "{err}");
        assert!(!target.exists(), "失败不得留下空文件");
    }

    #[test]
    fn 导出写盘按回车换行且编号连续() {
        let table = sample(vec![row("r1", Some("甲"), Some(1.5)), row("r2", Some("乙"), Some(2.0))]);
        let target = std::env::temp_dir().join("atelyx-table-srt-ok.srt");
        let out = export_table_srt(&table, "t", "d", "00:00:01,000", &target).unwrap();
        assert_eq!((out.cues, out.skipped), (2, 0));
        let text = std::fs::read_to_string(&target).unwrap();
        assert_eq!(
            text,
            "1\r\n00:00:01,000 --> 00:00:02,500\r\n甲\r\n\r\n2\r\n00:00:02,500 --> 00:00:04,500\r\n乙\r\n\r\n"
        );
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn 列预选优先命中台词语义() {
        let mut table = sample(Vec::new());
        table.fields = vec![field("f1", "备注", "text"), field("f2", "台词", "text"), field("f3", "时长（秒）", "duration")];
        assert_eq!(pick_default_text_field(&table).as_deref(), Some("f2"));
        assert_eq!(pick_default_duration_field(&table).as_deref(), Some("f3"));
    }

    #[test]
    fn 列预选无候选时为空() {
        let mut table = sample(Vec::new());
        table.fields = vec![field("f1", "镜号", "number")];
        assert!(pick_default_text_field(&table).is_none());
        assert!(pick_default_duration_field(&table).is_none());
    }

    #[test]
    fn 预览按输入不回退() {
        let table = sample(vec![row("r1", Some("一"), Some(1.0)), row("r2", Some("二"), None)]);
        let preview = preview_srt(&table, "t", "d", "00:00:02,000").unwrap();
        assert_eq!((preview.cues, preview.skipped), (1, 1));
        assert_eq!(preview.first_ms, 2000);
        assert_eq!(preview.end_ms, 3000);
        assert!(preview_srt(&table, "t", "d", "-1").is_err());
    }

    #[test]
    fn 解析容忍字节序标记缺编号与位置参数() {
        let raw = "\u{feff}1\n00:00:01,000 --> 00:00:02.500 X1:100 X2:200\n第一句\n\n\
                   00:00:03,000 --> 00:00:04,000\n第二句\n第三句\n";
        let parsed = parse_srt(raw).unwrap();
        assert_eq!(parsed.cues.len(), 2, "缺编号的块也要认出来");
        assert_eq!((parsed.cues[0].start_ms, parsed.cues[0].end_ms), (1000, 2500));
        assert_eq!(parsed.cues[0].text, "第一句");
        assert_eq!(parsed.cues[1].text, "第二句\n第三句", "同条多行文案保留换行");
        assert_eq!(parsed.skipped, 0);
    }

    #[test]
    fn 坏块跳过坏块全坏报错() {
        let raw = "1\n00:00:02,000 --> 00:00:01,000\n倒挂\n\n2\n没有时间码\n\n3\n00:00:01,000 --> 00:00:02,000\n正常\n";
        let parsed = parse_srt(raw).unwrap();
        assert_eq!((parsed.cues.len(), parsed.skipped), (1, 2));
        assert!(parse_srt("只有文字没有时间码").is_err());
        assert!(parse_srt("1\n00:00:02,000 --> 00:00:01,000\n倒挂\n").is_err());
    }

    #[test]
    fn 空白分隔行不把两条并成一块() {
        let raw = "1\n00:00:00,000 --> 00:00:01,000\n甲\n \n2\n00:00:02,000 --> 00:00:03,000\n乙\n";
        let parsed = parse_srt(raw).unwrap();
        assert_eq!(parsed.cues.len(), 2);
        assert_eq!(parsed.cues[1].text, "乙");
    }

    #[test]
    fn 导入插空行且前导空白不占行() {
        let raw = "1\n00:00:05,000 --> 00:00:06,000\n甲\n\n2\n00:00:08,000 --> 00:00:09,500\n乙\n";
        let parsed = parse_srt(raw).unwrap();
        let rows = import_rows(&parsed);
        assert_eq!(rows.len(), 3, "首条前的 5s 空白不插行，两条之间的 2s 空隙插一行");
        assert_eq!(rows[0].text, "甲");
        assert_eq!(rows[0].duration_secs, 1.0);
        assert_eq!(rows[1].text, "");
        assert_eq!(rows[1].duration_secs, 2.0);
        assert_eq!(rows[2].text, "乙");
        assert_eq!(rows[2].duration_secs, 1.5);
    }

    #[test]
    fn 导入后导出时间轴与原文件一致() {
        let raw = "1\n00:00:00,000 --> 00:00:01,250\n甲\n\n2\n00:00:03,000 --> 00:00:05,000\n乙\n";
        let parsed = parse_srt(raw).unwrap();
        let rows: Vec<TableRow> = import_rows(&parsed)
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                let mut values = serde_json::Map::new();
                values.insert("t".to_string(), Value::String(r.text));
                values.insert("d".to_string(), json!(r.duration_secs));
                TableRow { id: format!("r{i}"), values, height: None, styles: None, ai: None }
            })
            .collect();
        let table = sample(rows);
        let build = build_cues(&table, "t", "d", 0).unwrap();
        let spans: Vec<(u64, u64)> = build.cues.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        let origin: Vec<(u64, u64)> = parsed.cues.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        assert_eq!(spans, origin);
    }
}
