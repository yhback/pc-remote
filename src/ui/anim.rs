//! 움직임 효과. 딱딱하게 바뀌지 않도록 나타남, 마우스 올림, 선택 이동을 부드럽게 한다.
//! 설정에서 "움직임 효과"를 끄면 모두 즉시 바뀐다.

use egui::{Context, Id, Ui};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(true);

pub fn set_enabled(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// 처음엔 빠르고 끝에서 천천히 멈추는 곡선.
pub fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

#[allow(deprecated)]
fn key_id(key: impl Hash + std::fmt::Debug) -> Id {
    Id::new(("anim", key))
}

/// 이 키가 처음 그려진 때부터의 진행도(0에서 1). `delay`초 기다렸다가 `dur`초 동안 올라간다.
/// 바로 앞 화면 그리기에서 그려지지 않았던 키는 다시 처음부터 시작한다(다른 페이지에 갔다 돌아온 경우).
/// 시간 간격으로 판단하면 안 된다: 가만히 있는 창은 0.5초마다 한 번씩만 다시 그리므로 매번 처음부터 다시 나타나
/// 페이지가 계속 깜빡인다(원격으로 보던 PC의 설정 화면에서 실제로 났다).
pub fn appear(ctx: &Context, key: impl Hash + std::fmt::Debug, delay: f32, dur: f32) -> f32 {
    if !enabled() {
        return 1.0;
    }
    let id = key_id(key);
    let now = ctx.input(|i| i.time);
    let pass = ctx.cumulative_pass_nr();
    let (start, _) = ctx.data_mut(|d| {
        let e: &mut (f64, u64) = d.get_temp_mut_or_insert_with(id, || (now, pass));
        if pass > e.1 + 1 {
            e.0 = now;
        }
        e.1 = pass;
        *e
    });
    let t = ((now - start) as f32 - delay) / dur;
    if t < 1.0 {
        ctx.request_repaint();
    }
    ease_out(t)
}

/// 마우스를 올렸는지에 따라 0과 1 사이를 부드럽게 오간다.
pub fn hover(ctx: &Context, id: Id, on: bool) -> f32 {
    if enabled() {
        ctx.animate_bool_with_time(id, on, 0.14)
    } else if on {
        1.0
    } else {
        0.0
    }
}

/// 목표 값으로 부드럽게 따라간다(선택 표시가 미끄러지듯 움직일 때).
pub fn glide(ctx: &Context, id: Id, target: f32) -> f32 {
    if enabled() { ctx.animate_value_with_time(id, target, 0.2) } else { target }
}

/// 안쪽 내용을 서서히 나타내며 살짝 위로 올라오게 한다. `rise`는 시작할 때 아래로 내려 있는 거리.
pub fn reveal<R>(ui: &mut Ui, key: impl Hash + std::fmt::Debug, delay: f32, rise: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let t = appear(ui.ctx(), key, delay, 0.32);
    if t >= 1.0 {
        return add(ui);
    }
    ui.scope(|ui| {
        ui.set_opacity(t);
        ui.add_space((1.0 - t) * rise);
        add(ui)
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 전역 스위치(ON)를 같이 쓰므로 시험끼리 겹쳐 돌지 않게 한다.
    static LOCK: Mutex<()> = Mutex::new(());

    fn frame(ctx: &Context, time: f64, f: impl FnOnce(&Context)) {
        let raw = egui::RawInput { time: Some(time), ..Default::default() };
        let mut f = Some(f);
        let mut out = ctx.run_ui(raw, |ui| {
            if let Some(f) = f.take() {
                f(ui.ctx());
            }
        });
        // 화면에 실제로 그리지 않으므로 글꼴 그림은 받은 것으로 치고 비운다.
        // 비우지 않고 버리면 디버그 빌드(`cargo test`)에서 egui가 멈춘다. 릴리스 빌드에서는 차이가 없다.
        out.textures_delta.clear();
    }

    #[test]
    fn appear_goes_from_zero_to_one_then_restarts_after_absence() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let ctx = Context::default();
        let mut seen = Vec::new();
        // 0.1초 간격으로 계속 그린다(화면이 켜져 있는 동안과 같다)
        for i in 0..12 {
            frame(&ctx, 1.0 + i as f64 * 0.1, |c| seen.push(appear(c, "k", 0.1, 0.4)));
        }
        assert_eq!(seen[0], 0.0);
        assert_eq!(seen[1], 0.0, "지연 시간 동안은 0: {seen:?}");
        assert!(seen[2..5].iter().any(|v| *v > 0.0 && *v < 1.0), "진행 중 값이 있어야 함: {seen:?}");
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "줄어들면 안 됨: {seen:?}");
        assert_eq!(*seen.last().unwrap(), 1.0, "끝나면 1: {seen:?}");
        // 시간이 많이 지나도 매번 그렸다면(가만히 있는 창이 0.5초마다 다시 그리는 경우) 다시 나타나지 않는다
        let mut idle = 0.0;
        frame(&ctx, 3.0, |c| idle = appear(c, "k", 0.1, 0.4));
        frame(&ctx, 3.5, |c| idle = appear(c, "k", 0.1, 0.4));
        assert_eq!(idle, 1.0);
        // 한 번이라도 안 그려졌다가(다른 페이지) 다시 그리면 처음부터 시작한다
        frame(&ctx, 4.0, |_| {});
        let mut again = 1.0;
        frame(&ctx, 4.1, |c| again = appear(c, "k", 0.1, 0.4));
        assert_eq!(again, 0.0);
    }

    #[test]
    fn disabled_is_instant() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = Context::default();
        set_enabled(false);
        let mut v = 0.0;
        frame(&ctx, 1.0, |c| v = appear(c, "x", 0.5, 1.0));
        set_enabled(true);
        assert_eq!(v, 1.0);
    }
}
