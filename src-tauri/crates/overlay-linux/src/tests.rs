use crate::canvas::LinuxCanvas;
use crate::text::LinuxText;
use sayit_overlay_core::canvas::{FontFamily, ParagraphAlign, TextAlign, TextEngine, TextStyle};
use sayit_overlay_core::geom::PxRect;
use sayit_overlay_core::indicator::{Command, Indicator, IndicatorState};
use sayit_overlay_core::look::{Locale, Look, Profile, Theme, Tone};
use sayit_overlay_core::window::{Cx, OverlayModel};
use std::time::{Duration, Instant};

fn dark_look() -> Look {
    Look {
        profile: Profile::Css,
        theme: Theme {
            tone: Tone::Dark,
            accent: [255, 64, 19],
            custom_background: None,
        },
        glass: None,
        locale: Locale::ZhHans,
    }
}

fn cx<'a>(now: Instant, text: &'a LinuxText) -> Cx<'a, LinuxText> {
    Cx {
        now,
        dpi: 120,
        area: PxRect::new(0, 0, 2560, 1396),
        text,
    }
}

fn settle<M: OverlayModel<LinuxText, Command = Command>>(
    model: &mut M,
    text: &LinuxText,
    start: Instant,
) -> Instant {
    let mut now = start;
    for _ in 0..90 {
        now += Duration::from_millis(16);
        let ops = model.on_frame(0.016, &cx(now, text));
        assert!(!ops
            .iter()
            .any(|op| matches!(op, sayit_overlay_core::window::WindowOp::Hide)));
    }
    now
}

fn bright_pixels(pixels: &[u8]) -> usize {
    pixels
        .chunks_exact(4)
        .filter(|px| px[3] > 100 && (px[0] > 90 || px[1] > 90 || px[2] > 90))
        .count()
}

fn bright_pixels_in_rows(pixels: &[u8], width: u32, rows: std::ops::Range<u32>) -> usize {
    let start = (width * rows.start * 4) as usize;
    let end = (width * rows.end * 4) as usize;
    bright_pixels(&pixels[start..end])
}

fn opaque_bounds(pixels: &[u8], width: u32, height: u32) -> (u32, u32, u32, u32) {
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0;
    let mut max_y = 0;
    for y in 0..height {
        for x in 0..width {
            if pixels[((y * width + x) * 4 + 3) as usize] > 16 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x, min_y, max_x, max_y)
}

#[test]
fn text_layout_handles_chinese_and_latin() {
    let text = LinuxText::new();
    let style = TextStyle {
        family: FontFamily::SystemUi,
        size: 14.0,
        weight: 600,
        align: TextAlign::Leading,
        paragraph: ParagraphAlign::Near,
        wrap: false,
        line_spacing: None,
    };
    let wrap_style = TextStyle {
        wrap: true,
        ..style
    };
    let layout = text
        .layout("实时语音识别失败：api_key_missing", &style, 1000.0, 200.0)
        .expect("layout");
    let metrics = text.metrics(&layout);
    assert!(metrics.width > 120.0, "width = {}", metrics.width);
    assert!(metrics.height > 10.0, "height = {}", metrics.height);
    assert!(metrics.line_count >= 1);

    let wrapped = text
        .layout(
            "实时语音识别失败：api_key_missing",
            &wrap_style,
            120.0,
            400.0,
        )
        .expect("wrapped layout");
    assert!(text.metrics(&wrapped).line_count >= 2);
    assert!(text.metrics(&wrapped).height > metrics.height);
}

#[test]
fn indicator_renders_waveform_and_notice() {
    let text = LinuxText::new();
    let look = dark_look();
    let mut model = Indicator::<<LinuxText as TextEngine>::Layout>::new(&look).clickable();
    let start = Instant::now();
    let now = start;
    let _ = model.apply(Command::Prepare, &cx(now, &text));
    let _ = model.apply(
        Command::SetState(IndicatorState::Recording),
        &cx(now, &text),
    );
    let _ = model.apply(
        Command::SetWaveform {
            level: 0.6,
            peaks: vec![0.2, 0.5, 0.8, 0.4, 0.9, 0.3],
        },
        &cx(now, &text),
    );
    let now = settle(&mut model, &text, start);
    let frame = model.prepare_frame(&cx(now, &text)).expect("frame");
    assert_eq!((frame.bounds.width, frame.bounds.height), (575, 235));
    assert_eq!(frame.dpi, 120);
    let mut canvas = LinuxCanvas::new(
        frame.bounds.width as u32,
        frame.bounds.height as u32,
        frame.dpi,
        &text,
    )
    .expect("canvas");
    model.draw(&mut canvas, now);
    let pixels = canvas.pixels().to_vec();
    let bright = bright_pixels(&pixels);
    assert!(
        bright > 50,
        "waveform should draw bright bars, got {bright}"
    );
    let (min_x, min_y, max_x, max_y) = opaque_bounds(&pixels, 575, 235);
    // 胶囊水平居中：布局宽 460 DIP × 1.25 = 575px。
    let center = (min_x + max_x) as f32 / 2.0;
    assert!((center - 287.5).abs() < 2.0, "pill center = {center}");
    assert!(min_y > 100 && max_y < 230);

    // 中文错误通知：胶囊按文字变宽，图标与字形都有亮像素。
    let _ = model.apply(
        Command::ShowNotice("实时语音识别失败：api_key_missing".into()),
        &cx(now, &text),
    );
    let now = settle(&mut model, &text, now);
    let frame = model.prepare_frame(&cx(now, &text)).expect("notice frame");
    let mut canvas = LinuxCanvas::new(
        frame.bounds.width as u32,
        frame.bounds.height as u32,
        frame.dpi,
        &text,
    )
    .expect("canvas");
    model.draw(&mut canvas, now);
    let pixels = canvas.pixels().to_vec();
    let (min_x, _, max_x, _) = opaque_bounds(&pixels, 575, 235);
    assert!(
        max_x - min_x > 180,
        "notice pill should expand for text, width = {}",
        max_x - min_x
    );
    let bright = bright_pixels(&pixels);
    assert!(
        bright > 150,
        "notice icon/text should draw bright pixels, got {bright}"
    );
}

#[test]
fn indicator_renders_dictation_text_box() {
    let text = LinuxText::new();
    let look = dark_look();
    let mut model = Indicator::<<LinuxText as TextEngine>::Layout>::new(&look).clickable();
    let start = Instant::now();
    let _ = model.apply(Command::Prepare, &cx(start, &text));
    let _ = model.apply(
        Command::SetState(IndicatorState::Recording),
        &cx(start, &text),
    );
    let _ = model.apply(
        Command::SetText {
            text: "你好，世界 hello".into(),
            fade: false,
            preview_from: None,
        },
        &cx(start, &text),
    );
    let now = settle(&mut model, &text, start);
    let frame = model.prepare_frame(&cx(now, &text)).expect("frame");
    let mut canvas = LinuxCanvas::new(
        frame.bounds.width as u32,
        frame.bounds.height as u32,
        frame.dpi,
        &text,
    )
    .expect("canvas");
    model.draw(&mut canvas, now);
    let pixels = canvas.pixels().to_vec();
    let min_y = opaque_bounds(&pixels, 575, 235).1;
    // 文本框在胶囊上方展开。
    assert!(
        min_y < 120,
        "text box should extend above pill, top = {min_y}"
    );
    // dpi 120 下文字框底边在 150px、胶囊顶边在 163px，按中间透明间隔分区断言：
    // 字形像素随系统字体和是否命中 CJK 回退变化很大，波形是矢量填充基本恒定。
    let text_bright = bright_pixels_in_rows(&pixels, 575, 0..156);
    let waveform_bright = bright_pixels_in_rows(&pixels, 575, 156..235);
    assert!(
        text_bright > 50,
        "text box should draw glyphs, got {text_bright}"
    );
    assert!(
        waveform_bright > 50,
        "waveform should draw bars, got {waveform_bright}"
    );
}
