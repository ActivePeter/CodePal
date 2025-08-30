use crossterm::{
    event::{Event, KeyCode, KeyModifiers, poll, read},
    terminal::{disable_raw_mode, enable_raw_mode},
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use regex::Regex;
use std::env;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/**
 * 初步设计 mvp 验证
 * 1. 启动 pty
 * 2. 根据地址,进入目标终端输入claude
 * 3. 获取响应,显示
 * 4. 自动执行 /model
 * 5. 获取全部响应,根据匹配,在输出不同选项的单独输出
 */

/*
╭───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────╮
│                                                                                                                                                                                                                                                                                                                           │
│  Select Model                                                                                                                                                                                                                                                                                                             │
│  Switch between Claude models. Applies to this session and future Claude Code sessions. For custom model names, specify with --model.                                                                                                                                                                                     │
│                                                                                                                                                                                                                                                                                                                           │
│   ❯ 1. Default (recommended)  Use the default model (currently Sonnet 4) · $3/$15 per Mtok✔                                                                                                                                                                                                                               │
│     2. Opus                   Opus 4.1 for complex tasks · $15/$75 per Mtok                                                                                                                                                                                                                                               │
│     3. Opus Plan Mode         Use Opus 4.1 in plan mode, Sonnet 4 otherwise                                                                                                                                                                                                                                               │
│                                                                                                                                                                                                                                                                                                                           │
╰───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────╯
 Enter to confirm · Esc to exit


*/

fn main() -> Result<(), Box<dyn std::error::Error>> {
    print!("请输入目录路径: ");
    io::stdout().flush()?;

    let mut dir_path = String::new();
    io::stdin().read_line(&mut dir_path)?;
    let dir_path = dir_path.trim();

    let path = Path::new(dir_path);
    if !path.exists() {
        eprintln!("错误: 目录 '{}' 不存在", dir_path);
        return Ok(());
    }

    if !path.is_dir() {
        eprintln!("错误: '{}' 不是一个目录", dir_path);
        return Ok(());
    }

    env::set_current_dir(path)?;
    println!("已切换到目录: {}", path.display());

    let pty_system = native_pty_system();

    // 获取当前终端大小
    let (cols, rows) = crossterm::terminal::size()?;

    let mut pair = pty_system.openpty(PtySize {
        rows: rows,
        cols: cols,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    // 设置环境变量
    let mut cmd = CommandBuilder::new("claude");
    cmd.env("TERM", "xterm-256color");

    let mut child = pair.slave.spawn_command(cmd)?;

    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader()?;
    let mut writer = pair.master.take_writer()?;

    let output_buffer = Arc::new(Mutex::new(String::new()));

    // 创建 channel 用于 reader_thread 通知主线程 PTY 已关闭
    let (tx, rx) = mpsc::channel();

    let reader_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    // PTY 关闭，发送退出信号
                    let _ = tx.send(());
                    break;
                }
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    print!("{}", chunk);
                    io::stdout().flush().unwrap();
                    output_buffer.lock().unwrap().push_str(&chunk);

                    parse_tui_options(&output_buffer.lock().unwrap());
                }
                Err(_) => {
                    // PTY 读取错误，也发送退出信号
                    let _ = tx.send(());
                    break;
                }
            }
        }
    });

    enable_raw_mode()?;

    handle_input_loop(&mut writer, pair.master.as_mut(), rx)?;

    disable_raw_mode()?;
    let _ = child.wait();
    reader_thread.join().unwrap();

    Ok(())
}

// 抽取的输入循环函数
fn handle_input_loop(
    writer: &mut impl Write,
    master: &mut dyn MasterPty,
    rx: mpsc::Receiver<()>,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        // 首先检查是否收到退出信号
        if rx.try_recv().is_ok() {
            return Ok(()); // PTY 已关闭，退出程序
        }

        // 使用 poll 避免阻塞，这样可以定期检查退出信号
        if poll(Duration::from_millis(100))? {
            match read()? {
                Event::Key(event) => {
                    // 处理 Ctrl+C
                    if event.modifiers.contains(KeyModifiers::CONTROL) {
                        match event.code {
                            KeyCode::Char('c') => {
                                // 发送 Ctrl+C 信号到 PTY
                                writer.write_all(b"\x03")?;
                                writer.flush()?;
                            }
                            KeyCode::Char('d') => {
                                // Ctrl+D (EOF)
                                writer.write_all(b"\x04")?;
                                writer.flush()?;
                            }
                            KeyCode::Char('z') => {
                                // Ctrl+Z (挂起)
                                writer.write_all(b"\x1a")?;
                                writer.flush()?;
                            }
                            KeyCode::Char('l') => {
                                // Ctrl+L (清屏)
                                writer.write_all(b"\x0c")?;
                                writer.flush()?;
                            }
                            KeyCode::Char('q') => {
                                // Ctrl+q 手动退出程序
                                return Ok(()); // 返回而不是 break
                            }
                            _ => {}
                        }
                    } else {
                        // 处理普通按键
                        match event.code {
                            KeyCode::Char(c) => {
                                writer.write_all(&[c as u8])?;
                                writer.flush()?;
                            }
                            KeyCode::Enter => {
                                // 发送回车符
                                writer.write_all(b"\r")?;
                                writer.flush()?;
                            }
                            KeyCode::Backspace => {
                                // 发送 DEL 字符
                                writer.write_all(b"\x7f")?;
                                writer.flush()?;
                            }
                            KeyCode::Tab => {
                                writer.write_all(b"\t")?;
                                writer.flush()?;
                            }
                            KeyCode::Up => {
                                writer.write_all(b"\x1b[A")?;
                                writer.flush()?;
                            }
                            KeyCode::Down => {
                                writer.write_all(b"\x1b[B")?;
                                writer.flush()?;
                            }
                            KeyCode::Left => {
                                writer.write_all(b"\x1b[D")?;
                                writer.flush()?;
                            }
                            KeyCode::Right => {
                                writer.write_all(b"\x1b[C")?;
                                writer.flush()?;
                            }
                            KeyCode::Esc => {
                                writer.write_all(b"\x1b")?;
                                writer.flush()?;
                            }
                            _ => {}
                        }
                    }
                }
                Event::Resize(width, height) => {
                    // 处理终端大小变化
                    master.resize(PtySize {
                        rows: height,
                        cols: width,
                        pixel_width: 0,
                        pixel_height: 0,
                    })?;
                }
                _ => {}
            }
        } // 关闭 if poll() 语句块
    }
}

// 解析 TUI 选项并打印
fn parse_tui_options(output: &str) {
    // 专门匹配 Claude Code TUI 选项格式
    // 格式: │   ❯ 1. Default (recommended)  Use the default model...
    // 或:   │     2. Opus                   Opus 4.1 for complex tasks...
    let option_regex = Regex::new(r"│\s*❯?\s*(\d+)\.\s*(.+)").unwrap();

    let mut options = Vec::new();

    // 按行分割输出内容
    for line in output.lines() {
        if let Some(cap) = option_regex.captures(line) {
            if let (Some(num), Some(text)) = (cap.get(1), cap.get(2)) {
                let text_str = text.as_str().trim();
                // 截取选项描述的主要部分（去掉价格信息等）
                let clean_text = if let Some(price_pos) = text_str.find(" · $") {
                    &text_str[..price_pos]
                } else {
                    text_str
                };
                options.push((num.as_str().to_string(), clean_text.to_string()));
            }
        }
    }

    if !options.is_empty() {
        println!("\n--- 检测到 TUI 选项 ---");
        for (num, text) in options {
            println!("选项 {}: {}", num, text);
        }
        println!("--- 选项结束 ---\n");
    }
}
