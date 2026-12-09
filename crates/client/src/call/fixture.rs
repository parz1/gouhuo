// SPDX-License-Identifier: GPL-3.0-or-later

//! Offline UI fixture used only by the two preview examples. It owns no session,
//! audio device, identity, settings store or single-instance lock.

use std::{cell::RefCell, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{campfire, App, Audio, Call, ChatRow, Row, Seat, SeatGeometry, Session};

pub const CASES: &[&str] = &[
    "vad-waiting",
    "vad-sending",
    "muted",
    "deafened",
    "ptt-unbound",
    "ptt-waiting",
    "ptt-sending",
    "rebinding",
    "reconnecting",
    "capture-failed",
    "render-failed",
    "udp-failed",
    "tcp-fallback",
    "apm-failed",
    "weak-network",
    "long-nickname-key",
    "alone",
    "eight-members",
    "twelve-members",
    "member-menu",
    "chat",
    "diagnostics",
    "navigation",
];

pub struct Fixture {
    app: slint::Weak<App>,
    rows: Rc<VecModel<Row>>,
    seats: Rc<VecModel<Seat>>,
    waiting: Rc<VecModel<Seat>>,
    stage: RefCell<campfire::Stage>,
    timings: RefCell<Vec<(f32, f32, u128, u128)>>,
}

impl Fixture {
    pub fn install(app: &App) -> Rc<Self> {
        let audio = app.global::<Audio>();
        let call = app.global::<Call>();
        let rows = Rc::new(VecModel::default());
        let seats = Rc::new(VecModel::default());
        let waiting = Rc::new(VecModel::default());
        call.set_rows(ModelRc::from(rows.clone()));
        call.set_seats(ModelRc::from(seats.clone()));
        call.set_waiting(ModelRc::from(waiting.clone()));
        call.set_server_name("篝火 · 深夜小队".into());
        call.set_channel_name("游戏闲聊".into());
        let session = app.global::<Session>();
        session.set_nick("小鱼".into());
        session.set_my_fingerprint("离线预览身份 · 不使用真实账号".into());
        audio.set_vad_level(0.56);
        app.set_preview_enabled(true);
        call.set_can_create_channel(true);
        audio.set_capture_devices(ModelRc::from(Rc::new(VecModel::from(vec![
            "系统默认（预览）".into(),
        ]))));
        audio.set_render_devices(ModelRc::from(Rc::new(VecModel::from(vec![
            "系统默认（预览）".into(),
        ]))));
        let call = call;
        call.set_diagnostics("离线布局预览\n会话：模拟 · 不联网\n麦克风：模拟输入\n扬声器：模拟输出\n语音通路：模拟\n\nF1：760×520\nF2：400×360\nF3：切换状态\nF4：打开成员菜单\nTab / Shift+Tab / Esc / Space：实际 Slint 键盘路径".into());
        call.set_chat(ModelRc::from(Rc::new(VecModel::from(vec![
            ChatRow {
                sender: "阿杰".into(),
                time: "22:41".into(),
                body: "今晚就在这儿聊，准备好再开一局。".into(),
                is_me: false,
            },
            ChatRow {
                sender: "小鱼".into(),
                time: "22:42".into(),
                body: "收到。文字、导航、诊断切换时底栏都留在原位。".into(),
                is_me: true,
            },
        ]))));
        let fixture = Rc::new(Self {
            app: app.as_weak(),
            rows,
            seats,
            waiting,
            stage: RefCell::new(campfire::Stage::default()),
            timings: RefCell::new(Vec::new()),
        });
        fixture.stage.borrow_mut().set_channel(7);
        let f = fixture.clone();
        call.on_campfire_resized(move |w, h| f.resize(w, h));
        let f = fixture.clone();
        call.on_open_member(move |id| f.open_member(id));
        let f = fixture.clone();
        call.on_set_user_volume(move |id, value| {
            if let Some(app) = f.app.upgrade() {
                let mut member = app.global::<Call>().get_member_data();
                if member.id == id {
                    member.volume = value.round() as i32;
                    app.global::<Call>().set_member_data(member);
                }
                for index in 0..f.rows.row_count() {
                    let mut row = f.rows.row_data(index).unwrap();
                    if !row.is_channel && row.id == id {
                        row.volume = value.round() as i32;
                        f.rows.set_row_data(index, row);
                    }
                }
            }
        });
        let weak = app.as_weak();
        audio.on_toggle_mute(move || {
            if let Some(app) = weak.upgrade() {
                let audio = app.global::<Audio>();
                if !audio.get_self_deafened() {
                    audio.set_self_muted(!audio.get_self_muted());
                    audio.set_transmitting(false);
                    Self::refresh_presentation(&app);
                }
            }
        });
        let weak = app.as_weak();
        audio.on_toggle_deafen(move || {
            if let Some(app) = weak.upgrade() {
                let audio = app.global::<Audio>();
                audio.set_self_deafened(!audio.get_self_deafened());
                if audio.get_self_deafened() {
                    audio.set_self_muted(true);
                    audio.set_transmitting(false);
                }
                Self::refresh_presentation(&app);
            }
        });
        let weak = app.as_weak();
        app.on_toggle_settings(move || {
            if let Some(app) = weak.upgrade() {
                app.set_show_settings(!app.get_show_settings());
            }
        });
        let weak = app.as_weak();
        audio.on_set_ptt_mode(move |value| {
            if let Some(app) = weak.upgrade() {
                let audio = app.global::<Audio>();
                audio.set_ptt_mode(value);
                audio.set_transmitting(false);
                Self::refresh_presentation(&app);
            }
        });
        let weak = app.as_weak();
        audio.on_rebind_ptt(move || {
            if let Some(app) = weak.upgrade() {
                let audio = app.global::<Audio>();
                audio.set_ptt_mode(true);
                audio.set_rebinding(true);
                Self::refresh_presentation(&app);
            }
        });
        let weak = app.as_weak();
        audio.on_cancel_rebind(move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Audio>().set_rebinding(false);
                Self::refresh_presentation(&app);
            }
        });
        let weak = app.as_weak();
        call.on_show_diagnostics(move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Call>().set_diagnostics_open(true);
            }
        });
        let weak = app.as_weak();
        audio.on_retry_voice(move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Audio>().set_voice_error("".into());
                app.global::<Call>()
                    .set_voice_notice("正在探测语音通路，请稍候".into());
                Self::refresh_presentation(&app);
            }
        });
        let f = fixture.clone();
        call.on_join_channel(move |id| {
            if let Some(app) = f.app.upgrade() {
                if let Some(row) = f.rows.iter().find(|row| row.is_channel && row.id == id) {
                    app.global::<Call>().set_channel_name(row.name);
                }
            }
        });
        let weak = app.as_weak();
        call.on_leave(move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Session>().set_reconnecting("".into());
                app.global::<Call>()
                    .set_voice_notice("预览中的离开动作；此进程没有真实会话".into());
                Self::refresh_presentation(&app);
            }
        });
        fixture.apply("vad-waiting");
        fixture
    }

    /// Advance the same production scene for offline renderer cost isolation.
    /// This fixture never opens audio devices or network connections.
    // The static software snapshot example shares this fixture but never animates.
    #[allow(dead_code)]
    pub fn advance_scene(&self, dt: f32) {
        if let Some(app) = self.app.upgrade() {
            app.global::<Call>()
                .set_campfire_backdrop(self.stage.borrow_mut().advance(dt));
        }
    }

    // Simulated view-model output for these preview fixtures. There is no
    // presentation policy in CallPage: every command updates the supplied view.
    fn refresh_presentation(app: &App) {
        let call = app.global::<Call>();
        let audio = app.global::<Audio>();
        let reconnecting = app.global::<Session>().get_reconnecting();
        let voice_error = audio.get_voice_error();
        let voice_notice = call.get_voice_notice();
        let status = if !reconnecting.is_empty() {
            "正在重连"
        } else if call.get_udp_failed() {
            "语音通路异常"
        } else if !audio.get_input_available() && !voice_error.is_empty() {
            "麦克风输入不可用"
        } else if audio.get_self_deafened() {
            "已关闭声音 · 麦克风已关"
        } else if audio.get_self_muted() {
            "麦克风已关闭"
        } else if !audio.get_input_available() {
            "输入未就绪"
        } else if audio.get_transmitting() && !audio.get_render_available() {
            "正在发送 · 播放不可用"
        } else if audio.get_transmitting() {
            "正在发送"
        } else if !audio.get_render_available() {
            "播放不可用"
        } else if audio.get_ptt_mode() && audio.get_ptt_label().is_empty() {
            "未绑定说话键"
        } else if audio.get_ptt_mode() {
            "等待按键"
        } else {
            "等待人声"
        };
        call.set_self_status(status.into());
        call.set_recovery_message(if !reconnecting.is_empty() {
            reconnecting
        } else if !voice_error.is_empty() {
            voice_error
        } else if !voice_notice.is_empty() {
            voice_notice
        } else if call.get_udp_failed() {
            "语音通路未连通，正在自动恢复".into()
        } else {
            "".into()
        });
    }

    pub fn open_member(&self, id: i32) {
        if let Some(app) = self.app.upgrade() {
            if let Some(row) = self
                .rows
                .iter()
                .find(|row| !row.is_channel && !row.is_me && row.id == id)
            {
                let call = app.global::<Call>();
                call.set_member_data(row);
                call.set_member_id(id);
            }
        }
    }

    fn populate(&self, count: usize) {
        let app = self.app.upgrade().unwrap();
        let names = [
            app.global::<Session>().get_nick().to_string(),
            "阿杰".into(),
            "老张".into(),
            "超级长昵称的队友 · Lighthouse 2026".into(),
            "阿狸".into(),
            "小雨".into(),
            "橘子".into(),
            "Alex".into(),
            "第九位成员".into(),
            "第十位成员".into(),
            "Luna".into(),
            "Mika".into(),
        ];
        let mut rows = vec![Row {
            is_channel: true,
            id: 7,
            name: "游戏闲聊".into(),
            is_current: true,
            count: count as i32,
            can_edit: true,
            ..Default::default()
        }];
        let ids: Vec<_> = (1..=count as u32).collect();
        let mut map = campfire::SeatMap::default();
        map.update(7, 1, &ids);
        let mut seats = vec![Seat::default(); 8];
        let mut waiting = Vec::new();
        for (index, name) in names.iter().enumerate().take(count) {
            let id = index as u32 + 1;
            let seed = campfire::stone_seed(&id.to_le_bytes());
            let name = name.clone();
            rows.push(Row {
                id: id as i32,
                name: name.clone().into(),
                depth: 1,
                is_me: index == 0,
                muted: index == 2 || index == 0 && app.global::<Audio>().get_self_muted(),
                deafened: index == 0 && app.global::<Audio>().get_self_deafened(),
                speaking: index == 1,
                volume: 100,
                role: if index == 1 { 4 } else { 2 },
                can_kick: index != 0,
                can_ban: index != 0,
                can_set_role: index != 0,
                ..Default::default()
            });
            let seat = Seat {
                present: true,
                id: id as i32,
                name: name.clone().into(),
                glyph: campfire::glyph(&name).into(),
                seed: seed as i32,
                muted: rows.last().unwrap().muted,
                deafened: rows.last().unwrap().deafened,
                speaking: index == 1,
                is_me: index == 0,
                volume: 100,
                role: rows.last().unwrap().role,
                can_kick: index != 0,
                can_ban: index != 0,
                can_set_role: index != 0,
                ..Default::default()
            };
            if let Some(position) = map.seat_of(id) {
                seats[position] = seat;
            } else {
                waiting.push(seat);
            }
        }
        rows.push(Row {
            is_channel: true,
            id: 8,
            name: "安静休息".into(),
            count: 0,
            can_edit: true,
            can_delete: true,
            ..Default::default()
        });
        self.rows.set_vec(rows);
        self.seats.set_vec(seats);
        self.waiting.set_vec(waiting);
        app.global::<Call>().set_channel_count(count as i32);
        let size = self.stage.borrow().size();
        self.resize(size.0, size.1);
    }

    pub fn resize(&self, w: f32, h: f32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let start = std::time::Instant::now();
        {
            let mut stage = self.stage.borrow_mut();
            stage.set_size((w, h));
            app.global::<Call>().set_campfire_backdrop(stage.still());
        }
        let stage_us = start.elapsed().as_micros();
        let stones_start = std::time::Instant::now();
        app.global::<Call>()
            .set_scene_geometry(ModelRc::from(Rc::new(VecModel::from(
                campfire::seat_geometry((w, h))
                    .into_iter()
                    .map(|(x, y, size, up)| SeatGeometry { x, y, size, up })
                    .collect::<Vec<_>>(),
            ))));
        for index in 0..self.seats.row_count() {
            let mut seat = self.seats.row_data(index).unwrap();
            if seat.present {
                let images = campfire::stone_images(seat.seed as u32, index, (w, h));
                seat.stone = images.0;
                seat.stone_talking = images.1;
                self.seats.set_row_data(index, seat);
            }
        }
        self.timings
            .borrow_mut()
            .push((w, h, stage_us, stones_start.elapsed().as_micros()));
    }

    pub fn write_timings(&self, path: &std::path::Path) -> std::io::Result<()> {
        let mut text = String::from(
            "# Offline fixture only: CPU stage render and stone generation; excludes native UI first frame/DNS/audio/network\nwidth,height,stage_us,geometry_and_stones_us\n",
        );
        for (w, h, stage, stones) in self.timings.borrow().iter() {
            text.push_str(&format!("{w},{h},{stage},{stones}\n"));
        }
        std::fs::write(path, text)
    }

    pub fn apply(&self, case: &str) {
        let app = self.app.upgrade().unwrap();
        app.global::<Call>().set_member_id(-1);
        app.set_show_settings(false);
        let call = app.global::<Call>();
        call.set_tree_open(false);
        call.set_chat_open(false);
        call.set_diagnostics_open(false);
        let session = app.global::<Session>();
        session.set_nick("小鱼".into());
        session.set_reconnecting("".into());
        app.global::<Audio>().set_voice_error("".into());
        call.set_voice_notice("".into());
        app.global::<Audio>().set_processor_warning("".into());
        let call = call;
        call.set_quality_warning("".into());
        call.set_self_status("等待人声".into());
        call.set_recovery_message("".into());
        let audio = app.global::<Audio>();
        audio.set_self_muted(false);
        audio.set_self_deafened(false);
        audio.set_ptt_mode(false);
        audio.set_ptt_label("鼠标侧键".into());
        audio.set_rebinding(false);
        audio.set_input_available(true);
        audio.set_render_available(true);
        audio.set_input_level(0.34);
        let call = call;
        call.set_tcp_voice(false);
        call.set_udp_ok(true);
        call.set_udp_failed(false);
        audio.set_transmitting(false);
        match case {
            "vad-sending" => {
                let audio = audio;
                audio.set_transmitting(true);
                audio.set_input_level(0.76);
            }
            "muted" => audio.set_self_muted(true),
            "deafened" => {
                let audio = audio;
                audio.set_self_muted(true);
                audio.set_self_deafened(true);
            }
            "ptt-unbound" => {
                let audio = audio;
                audio.set_ptt_mode(true);
                audio.set_ptt_label("".into());
            }
            "ptt-waiting" => audio.set_ptt_mode(true),
            "ptt-sending" => {
                let audio = audio;
                audio.set_ptt_mode(true);
                audio.set_transmitting(true);
                audio.set_input_level(0.76);
            }
            "rebinding" => {
                let audio = audio;
                audio.set_ptt_mode(true);
                audio.set_rebinding(true);
            }
            "reconnecting" => {
                session.set_reconnecting("连接中断，正在重连，频道和成员暂时保留".into());
                audio.set_input_available(false);
            }
            "capture-failed" => {
                let audio = audio;
                audio.set_input_available(false);
                audio.set_voice_error("麦克风不可用：设备已移除，请重新选择设备".into());
                call.set_self_status("麦克风输入不可用".into());
            }
            "render-failed" => {
                let audio = audio;
                audio.set_render_available(false);
                audio.set_voice_error("播放不可用：扬声器已移除；麦克风仍在发送".into());
                audio.set_transmitting(true);
                audio.set_input_level(0.76);
                call.set_self_status("正在发送 · 播放不可用".into());
            }
            "tcp-fallback" => {
                let call = call;
                call.set_tcp_voice(true);
                call.set_udp_ok(false);
            }
            "apm-failed" => {
                audio.set_processor_warning(
                    client_runtime::ProcessorStatus::Failed.warning().into(),
                );
            }
            "weak-network" => {
                let call = call;
                call.set_quality_warning("接收语音质量波动（1 路） · 详情见诊断信息".into());
                call.set_diagnostic_recording(true);
                call.set_diagnostic_export_status("".into());
                call.set_diagnostics("UDP：双向保活正常\n接收语音会话 8：卡顿（最近10秒，接收估计）\n播放缺帧：5.0% / 最长连续缺帧：6\n迟到：4 / 乱序：8 / PLC：8.0%\n本地缓冲跨度：60 ms / 目标缓冲：40 ms\n\n时间线自动保留最近5分钟，无需提前开启记录。\n不录音，不保存聊天、昵称、设备名称或密钥。".into());
            }
            "udp-failed" => {
                let call = call;
                call.set_udp_failed(true);
                call.set_udp_ok(false);
            }
            "long-nickname-key" => {
                session.set_nick("非常非常长的自我昵称 · Lighthouse 2026".into());
                let audio = audio;
                audio.set_ptt_mode(true);
                audio.set_ptt_label("Left Control + Mouse Extra Button 2".into());
            }
            "chat" => call.set_chat_open(true),
            "diagnostics" => call.set_diagnostics_open(true),
            "navigation" => call.set_tree_open(true),
            _ => {}
        }
        self.populate(match case {
            "alone" => 1,
            "eight-members" => 8,
            "twelve-members" => 12,
            _ => 4,
        });
        session.set_connected(true);
        Self::refresh_presentation(&app);
        if case == "member-menu" {
            self.open_member(4);
        }
        app.set_preview_case(case.into());
    }
}
