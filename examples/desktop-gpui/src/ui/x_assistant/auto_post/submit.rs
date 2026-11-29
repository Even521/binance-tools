//! X 发帖页面操作与提交结果核验。
//!
//! 提交前必须确认 compose URL、输入框、正文和提交按钮；点击后若结果不明确，
//! 记录为 unknown，绝不在本流程中自动重试。

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use super::content::PreparedPost;
use crate::ui::x_assistant::ocr_status::recognize_send_status;
use crate::ui::x_assistant::{automation, ocr};
use anyhow::{Context, ensure};

static POST_BUTTON_OCR_WORKERS: AtomicUsize = AtomicUsize::new(0);
const MAX_POST_BUTTON_OCR_WORKERS: usize = 2;
const POST_BUTTON_OCR_TIMEOUT: Duration = Duration::from_secs(30);

fn locate_post_submit_button_interruptibly(
    path: &std::path::Path,
    cancel: &AtomicBool,
) -> anyhow::Result<Option<(i32, i32)>> {
    POST_BUTTON_OCR_WORKERS
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |running| {
            (running < MAX_POST_BUTTON_OCR_WORKERS).then_some(running + 1)
        })
        .map_err(|running| {
            anyhow::anyhow!(
                "已有 {running} 个发帖按钮 OCR 线程未结束，达到安全并发上限 {MAX_POST_BUTTON_OCR_WORKERS}"
            )
        })?;

    let path = path.to_path_buf();
    let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("post-submit-button-ocr".to_string())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ocr::locate_post_submit_button(&path)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("发帖按钮 OCR 工作线程异常退出")));
            POST_BUTTON_OCR_WORKERS.fetch_sub(1, Ordering::AcqRel);
            let _ = result_tx.send(result);
        });
    if let Err(error) = worker {
        POST_BUTTON_OCR_WORKERS.fetch_sub(1, Ordering::AcqRel);
        return Err(error).context("启动发帖按钮 OCR 工作线程失败");
    }

    let started = Instant::now();
    loop {
        check_cancel(cancel)?;
        let elapsed = started.elapsed();
        if elapsed >= POST_BUTTON_OCR_TIMEOUT {
            anyhow::bail!(
                "发帖按钮 OCR 超过 {} 秒仍未完成；停止本次未提交操作",
                POST_BUTTON_OCR_TIMEOUT.as_secs()
            );
        }
        match result_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("发帖按钮 OCR 工作线程提前退出")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Published,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct SubmitResult {
    pub post_id: i64,
    pub outcome: SubmitOutcome,
    pub message: String,
}

fn screenshot_path(post_id: i64, label: &str) -> anyhow::Result<PathBuf> {
    crate::tasks::request_screenshot_cleanup();
    // 每条发帖记录使用独立目录，目录名直接对应 x_published_posts.id。
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("data")
        .join("x_assistant")
        .join("auto_post")
        .join(post_id.to_string());
    std::fs::create_dir_all(&root).with_context(|| {
        format!(
            "创建发帖记录 {} 的截图目录失败：{}",
            post_id,
            root.display()
        )
    })?;
    let timestamp = app_log::beijing_now().format("%Y%m%d-%H%M%S%.3f");
    Ok(root.join(format!("post-{post_id}-{timestamp}-{label}.png")))
}

fn check_cancel(cancel: &AtomicBool) -> anyhow::Result<()> {
    ensure!(
        !cancel.load(Ordering::Acquire),
        "自动发帖已停止；当前尚未点击发布"
    );
    Ok(())
}

fn wait_or_cancel(cancel: &AtomicBool, duration: Duration) -> anyhow::Result<()> {
    let mut remaining = duration;
    while !remaining.is_zero() {
        check_cancel(cancel)?;
        let slice = remaining.min(Duration::from_millis(100));
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
    Ok(())
}

fn capture_window(post_id: i64, label: &str) -> anyhow::Result<PathBuf> {
    let path = screenshot_path(post_id, label)?;
    // 与自动回复保持一致：只截取浏览器客户区，不截取整个桌面或任务栏。
    let (expected_width, expected_height) = automation::native::get_window_client_size()?;
    anyhow::ensure!(
        expected_width >= 800 && expected_height >= 600,
        "浏览器客户区尺寸异常（{}x{}），停止自动发帖截图",
        expected_width,
        expected_height
    );

    automation::native::capture_window(&path)?;
    let image =
        image::open(&path).with_context(|| format!("读取自动发帖截图失败：{}", path.display()))?;
    anyhow::ensure!(
        image.width() >= 800 && image.height() >= 600,
        "自动发帖截图尺寸异常（{}x{}）",
        image.width(),
        image.height()
    );
    anyhow::ensure!(
        image.width().abs_diff(expected_width) <= 4
            && image.height().abs_diff(expected_height) <= 4,
        "自动发帖截图与浏览器客户区尺寸不一致：截图={}x{}，窗口={}x{}",
        image.width(),
        image.height(),
        expected_width,
        expected_height
    );
    automation::log_post_event(&format!(
        "[自动发帖] 浏览器客户区截图已保存：{}，尺寸 {}x{}",
        path.display(),
        image.width(),
        image.height()
    ));
    Ok(path)
}

fn capture_desktop(post_id: i64, label: &str) -> anyhow::Result<PathBuf> {
    let path = screenshot_path(post_id, label)?;
    automation::native::capture_desktop(&path)?;
    Ok(path)
}

/// 在关键鼠标操作前重新读取浏览器地址栏，避免旧截图/旧 OCR 结果继续驱动点击。
fn ensure_x_compose_route(post_id: i64, label: &str) -> anyhow::Result<()> {
    let route_image = capture_desktop(post_id, label)?;
    let address = ocr::recognize_current_url(&route_image)?
        .context("无法重新确认浏览器地址栏；为避免误点，停止自动发帖")?;
    ensure!(
        ocr::is_x_compose_post_address(&address),
        "浏览器当前地址已不是 X 发帖页面（识别到：{address}）；为避免误点，停止自动发帖"
    );
    automation::log_post_event(&format!("[自动发帖] 二次地址校验通过：{address}"));
    Ok(())
}

fn leave_unsubmitted_compose(post_id: i64) -> anyhow::Result<()> {
    automation::native::navigate_to_x_home()?;
    thread::sleep(Duration::from_millis(700));
    let confirmation = capture_desktop(post_id, "unsubmitted-leave-confirmation")?;
    if ocr::recognize_browser_leave_confirmation(&confirmation)? {
        automation::log_post_event(
            "[自动发帖] 识别到浏览器离站确认框；当前明确未点击发布，按回车确认离开并丢弃未提交草稿",
        );
        automation::native::press_enter()?;
        thread::sleep(Duration::from_millis(900));
    }

    let route_image = capture_desktop(post_id, "unsubmitted-home-route-check")?;
    let address = ocr::recognize_current_url(&route_image)?;
    ensure!(
        address.as_deref().is_some_and(ocr::is_x_home_address),
        "清理未提交草稿后仍未确认回到 X 首页，当前地址={address:?}"
    );
    automation::log_post_event("[自动发帖] 已确认离开未提交的发帖页面并返回 X 首页");
    Ok(())
}

/// 执行一条已预留的发帖任务。该函数要求调用方已经持有统一浏览器锁。
pub fn submit_prepared_post(
    post: &PreparedPost,
    cancel: &AtomicBool,
) -> anyhow::Result<SubmitResult> {
    let mut click_attempted = false;

    let operation = (|| -> anyhow::Result<SubmitResult> {
        automation::log_post_event(&format!(
            "[自动发帖][08/12] 浏览器提交任务开始，数据库记录 ID={}，正文长度={} 字符",
            post.post_id,
            post.content.chars().count()
        ));
        check_cancel(cancel)?;
        // 优先复用自动回复正在使用的 Chrome 窗口；只有确实找不到浏览器时才启动新窗口。
        if automation::native::activate_browser().is_ok() {
            automation::log_post_event(
                "[自动发帖][08/12] 复用当前浏览器并导航到 https://x.com/compose/post",
            );
            automation::native::navigate_to_x_compose()
                .context("复用现有浏览器并导航到 X 发帖页面失败")?;
            wait_or_cancel(cancel, Duration::from_secs(4))?;
        } else {
            automation::log_post_event(
                "[自动发帖][08/12] 未发现浏览器，启动 Chrome 并打开 https://x.com/compose/post",
            );
            super::super::option::open_chrome().context("首次启动 Chrome 并打开 X 发帖页面失败")?;
            wait_or_cancel(cancel, Duration::from_secs(5))?;
            automation::native::activate_browser()
                .context("Chrome 已启动，但未能切换到浏览器窗口")?;
            wait_or_cancel(cancel, Duration::from_secs(4))?;
        }
        automation::log_post_event("[自动发帖] 浏览器窗口已就绪，开始地址栏 OCR 校验");

        // 不再只等待固定 9 秒识别一次。页面加载、浏览器绘制和 OCR 偶发漏识别
        // 都可能造成首张截图无文字；每秒重试，直到识别到目标地址或超时。
        automation::log_post_event("[自动发帖][09/12] 校验 X 发帖页面地址，最多重试 20 次");
        let mut confirmed_url = None;
        for attempt in 1..=20 {
            check_cancel(cancel)?;
            let route_image =
                capture_desktop(post.post_id, &format!("compose-route-{attempt:02}"))?;
            match ocr::recognize_current_url(&route_image) {
                Ok(Some(url)) if ocr::is_x_compose_post_address(&url) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/20 次截图识别到 X 发帖地址：{url}"
                    ));
                    confirmed_url = Some(url);
                    break;
                }
                Ok(Some(url)) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/20 次识别到地址但不是发帖页：{url}，继续等待页面就绪"
                    ));
                }
                Ok(None) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/20 次截图未识别到地址栏文字，1 秒后重试"
                    ));
                }
                Err(error) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/20 次地址栏 OCR 出错：{error:#}，1 秒后重试"
                    ));
                }
            }
            if attempt < 20 {
                wait_or_cancel(cancel, Duration::from_secs(1))?;
            }
        }
        ensure!(
            confirmed_url.is_some(),
            "连续 20 次截图仍未能通过 OCR 确认 X 发帖地址；请检查浏览器是否加载完成及截图是否清晰"
        );
        automation::log_post_event("[自动发帖] 地址栏校验通过，确认进入 X 发帖页面");

        // URL 已进入 compose/post 后，页面组件仍可能尚未完成渲染；多次采样等待输入框出现。
        // 每次使用新截图，避免把页面刚加载时的一次 OCR 漏识别当成最终失败。
        automation::log_post_event("[自动发帖][10/12] 等待发帖弹窗和输入框加载，最多重试 15 次");
        let mut input_point = None;
        for attempt in 1..=15 {
            check_cancel(cancel)?;
            let image = capture_window(post.post_id, &format!("compose-empty-{attempt:02}"))?;
            match ocr::locate_post_composer_input(&image) {
                Ok(Some(point)) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/15 次截图识别到发帖输入框"
                    ));
                    input_point = Some(point);
                    break;
                }
                Ok(None) => automation::log_post_event(&format!(
                    "[自动发帖] 第 {attempt}/15 次截图尚未识别到发帖输入框，等待页面加载"
                )),
                Err(error) => automation::log_post_event(&format!(
                    "[自动发帖] 第 {attempt}/15 次输入框 OCR 暂时失败：{error:#}；等待后重试"
                )),
            }
            if attempt < 15 {
                wait_or_cancel(cancel, Duration::from_secs(1))?;
            }
        }

        let input_point = input_point
            .context("等待 15 次仍未能通过 OCR 定位发帖输入框；未输入正文、未点击发布")?;
        // 页面稳定并识别到输入框后，再核对地址，避免旧截图或主页内容触发点击。
        ensure_x_compose_route(post.post_id, "compose-route-recheck-before-input")?;
        let (width, height) = automation::native::get_window_client_size()?;
        automation::log_post_event(&format!(
            "[自动发帖] 已识别发帖输入框，客户区坐标=({}, {})",
            input_point.0, input_point.1
        ));
        ensure!(
            input_point.0 >= (width as f32 * 0.28) as i32
                && input_point.0 <= (width as f32 * 0.68) as i32
                && input_point.1 >= (height as f32 * 0.12) as i32
                && input_point.1 <= (height as f32 * 0.85) as i32,
            "OCR 输入框坐标不在页面中央的发帖弹窗范围内（({}, {})）；拒绝点击",
            input_point.0,
            input_point.1
        );
        ensure!(
            input_point.0 >= 0
                && input_point.1 >= 0
                && input_point.0 < width as i32
                && input_point.1 < height as i32,
            "OCR 发帖输入框坐标超出浏览器客户区"
        );

        automation::log_post_event("[自动发帖][10/12] 点击输入框并输入待发布正文");
        automation::native::click_at_client_position(input_point.0, input_point.1)?;
        thread::sleep(Duration::from_millis(250));
        automation::native::type_text(&post.content)?;
        wait_or_cancel(cancel, Duration::from_millis(900))?;

        automation::log_post_event("[自动发帖][11/12] 截图并核验正文内容");
        let typed_image = capture_window(post.post_id, "compose-typed")?;
        // 如果点击输入框时弹窗已关闭或页面跳回主页，立即停止；
        // 不能仅凭中央区域出现相似正文就继续定位提交按钮。
        ensure_x_compose_route(post.post_id, "compose-route-recheck-after-typing")?;
        let content_verified = ocr::verify_post_composer_content(&typed_image, &post.content)?;
        automation::log_post_event(&format!(
            "[自动发帖] 正文 OCR 核验结果：{}",
            if content_verified { "通过" } else { "失败" }
        ));
        ensure!(
            content_verified,
            "发帖正文输入后未通过 OCR 核验，未点击发布"
        );

        automation::log_post_event("[自动发帖][11/12] 定位并校验提交按钮");
        let submit_point = locate_post_submit_button_interruptibly(&typed_image, cancel)?
            .context("未能通过 OCR 可靠定位 Post/发帖按钮，未点击发布")?;
        automation::log_post_event(&format!(
            "[自动发帖] 已识别弹窗发帖按钮，客户区坐标=({}, {})",
            submit_point.0, submit_point.1
        ));
        ensure!(
            submit_point.0 >= 0
                && submit_point.1 >= 0
                && submit_point.0 < width as i32
                && submit_point.1 < height as i32,
            "OCR 提交按钮坐标超出浏览器客户区"
        );

        check_cancel(cancel)?;
        binance_tools::db::x_posting::mark_post_submitting_blocking(post.post_id)?;
        // 从这一行起，鼠标事件可能部分生效；任何错误都必须记为 unknown。
        automation::log_post_event("[自动发帖][12/12] 点击提交并核验平台结果");
        click_attempted = true;
        automation::native::click_at_client_position(submit_point.0, submit_point.1)?;
        automation::log_post_event("[自动发帖] 发帖按钮点击动作已执行");

        // 点击发布后绝不再次点击。第一张截图必须紧跟提交动作，避免错过短暂成功提示；
        // 随后继续补查 3 张截图，每张只执行一次 OCR。
        let mut published = false;
        let mut last_result_page = None;

        for attempt in 1..=4 {
            check_cancel(cancel)?;
            if attempt > 1 {
                wait_or_cancel(cancel, Duration::from_secs(1))?;
            }

            let label = if attempt == 1 {
                "after-submit-immediate".to_string()
            } else {
                format!("after-submit-status-check-{attempt:02}")
            };
            let result_page = capture_desktop(post.post_id, &label)?;
            last_result_page = Some(result_page.clone());

            if attempt == 1 {
                // 先保留提交后的即时画面，再移动鼠标，避免短暂 toast 在操作期间消失。
                let cursor_x = (width as i32 - 24).max(0);
                let cursor_y = (height as i32 / 2).max(0);
                match automation::native::move_cursor_to_client_position(cursor_x, cursor_y) {
                    Ok(()) => automation::log_post_event(
                        "[自动发帖] 已保存提交后的即时截图，再将鼠标移到浏览器右侧空白区域",
                    ),
                    Err(error) => automation::log_post_event(&format!(
                        "[自动发帖] 即时截图已保存，但鼠标未能移开：{error:#}；继续核验"
                    )),
                }
            }

            // 优先识别 X 页面底部的蓝色成功 toast。该专用识别会扫描底部全宽区域，
            // 并使用灰度及多阈值模式；整屏状态识别作为第二道补充检查。
            match ocr::recognize_post_sent_toast(&result_page) {
                Ok(true) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/4 次底部 toast OCR 识别到 X 发布成功提示，确认发布成功；立即结束核验"
                    ));
                    published = true;
                    break;
                }
                Ok(false) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/4 次底部 toast OCR 未识别到成功提示，继续执行整屏状态识别"
                    ));
                }
                Err(error) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/4 次底部 toast OCR 识别失败：{error:#}；继续执行整屏状态识别"
                    ));
                }
            }

            match recognize_send_status(&result_page) {
                Ok(status) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/4 次整图 PP-OCR 状态：sent={}，already_sent={}，rate_limited={}，retryable_error={}",
                        status.sent,
                        status.already_sent,
                        status.rate_limited,
                        status.retryable_error
                    ));
                    if status.sent {
                        automation::log_post_event(&format!(
                            "[自动发帖] 第 {attempt}/4 次整屏 OCR 识别到发布成功提示，确认发布成功；立即结束核验"
                        ));
                        published = true;
                        break;
                    }
                    if !status.already_sent && !status.rate_limited && !status.retryable_error {
                        match ocr::verify_posted_content_on_home(
                            &result_page,
                            &post.content,
                            &status.recognized_text,
                        ) {
                            Ok(true) => {
                                automation::log_post_event(&format!(
                                    "[自动发帖] 第 {attempt}/4 次未捕获短暂成功 toast，但已确认返回 X 首页且页面正文与本帖匹配；确认发布成功"
                                ));
                                published = true;
                                break;
                            }
                            Ok(false) => {}
                            Err(error) => automation::log_post_event(&format!(
                                "[自动发帖] 第 {attempt}/4 次首页正文二次核验失败：{error:#}；继续只读核验，不会再次点击发布"
                            )),
                        }
                    }
                }
                Err(error) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 第 {attempt}/4 次整图 PP-OCR 状态识别失败：{error:#}；不会再次点击发布"
                    ));
                }
            }
        }

        let result_page =
            last_result_page.context("提交后未能保存任何结果截图；发布状态保持 Unknown")?;
        if published {
            binance_tools::db::x_posting::mark_post_published_blocking(post.post_id, None)?;
            let message = format!(
                "已识别 X 底部发布成功提示“你的贴已发送。查看”，确认发布成功。截图：{}",
                result_page.display()
            );
            automation::log_post_event(&format!(
                "[自动发帖][12/12] 流程结束，更新本地发布状态，记录 ID={} 状态=Published；成功提示截图={}",
                post.post_id,
                result_page.display()
            ));
            // 已确认发布成功后回到时间线，下一轮自动回复可直接接手同一个标签页。
            match automation::native::navigate_to_x_home() {
                Ok(()) => {
                    automation::log_post_event(
                        "[自动发帖] 已复用当前 Chrome 标签页返回 https://x.com/home，准备交还自动回复流程",
                    );
                    thread::sleep(Duration::from_secs(3));
                }
                Err(error) => {
                    automation::log_post_event(&format!(
                        "[自动发帖] 发布已确认，但返回 X 首页失败；保留已发布状态，自动回复后续可自行恢复：{error:#}"
                    ));
                }
            }
            Ok(SubmitResult {
                post_id: post.post_id,
                outcome: SubmitOutcome::Published,
                message,
            })
        } else {
            let reason = format!(
                "已点击发帖按钮，但连续 4 次整图 PP-OCR 状态检查均未识别到“你的贴已发送。查看”成功提示。最后截图：{}。发布结果不确定，禁止自动重发。",
                result_page.display()
            );
            binance_tools::db::x_posting::mark_post_unknown_blocking(post.post_id, &reason)?;
            automation::log_post_event(&format!(
                "[自动发帖][12/12] 流程结束，更新本地发布状态，记录 ID={} 状态=Unknown；未识别到整图发送成功状态；最后截图={}",
                post.post_id,
                result_page.display()
            ));
            Ok(SubmitResult {
                post_id: post.post_id,
                outcome: SubmitOutcome::Unknown,
                message: reason,
            })
        }
    })();

    match operation {
        Ok(result) => Ok(result),
        Err(error) => {
            let reason = format!("{error:#}");
            automation::log_post_event(&format!(
                "[自动发帖] 流程中止：记录 ID={}，是否已尝试点击发帖按钮={}，错误={}",
                post.post_id, click_attempted, reason
            ));
            if click_attempted {
                // 不确定的点击结果绝不能降级成 failed，否则恢复逻辑可能重发。
                let _ = binance_tools::db::x_posting::mark_post_unknown_blocking(
                    post.post_id,
                    &format!("提交动作可能已发生，但后续流程失败：{reason}"),
                );
            } else {
                let _ =
                    binance_tools::db::x_posting::mark_post_failed_blocking(post.post_id, &reason);
                if let Err(cleanup_error) = leave_unsubmitted_compose(post.post_id) {
                    automation::log_post_event(&format!(
                        "[自动发帖] 确认未点击发布，但关闭草稿/返回 X 首页失败：{cleanup_error:#}"
                    ));
                }
            }
            Err(error)
        }
    }
}
