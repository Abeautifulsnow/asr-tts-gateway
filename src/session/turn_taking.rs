/// Turn-Taking Manager: 管理对话话轮转换状态
use super::types::{TurnState, TurnTakingMetrics};

#[derive(Debug, Clone, PartialEq)]
pub enum TurnStatus {
    Idle,
    Listening,
    Processing,
    Speaking,
}

impl TurnStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Listening => "listening",
            Self::Processing => "processing",
            Self::Speaking => "speaking",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TurnOwner {
    User,
    Ai,
}

impl TurnOwner {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Ai => "ai",
        }
    }
}

pub struct TurnTakingManager {
    status: TurnStatus,
    current_turn: Option<TurnOwner>,
    is_interrupted: bool,
    turn_start_time: Option<std::time::Instant>,
    total_turns: u32,
    interrupt_count: u32,
    user_turn_durations: Vec<u64>,
    ai_turn_durations: Vec<u64>,

    on_state_change: Option<Box<dyn Fn(TurnState) + Send + Sync>>,
    on_interrupt: Option<Box<dyn Fn() + Send + Sync>>,
}

impl TurnTakingManager {
    pub fn new() -> Self {
        Self {
            status: TurnStatus::Idle,
            current_turn: None,
            is_interrupted: false,
            turn_start_time: None,
            total_turns: 0,
            interrupt_count: 0,
            user_turn_durations: Vec::new(),
            ai_turn_durations: Vec::new(),
            on_state_change: None,
            on_interrupt: None,
        }
    }

    pub fn on_user_speech_start(&mut self) {
        if self.status == TurnStatus::Speaking {
            self.handle_barge_in();
            return;
        }
        self.status = TurnStatus::Listening;
        self.current_turn = Some(TurnOwner::User);
        self.turn_start_time = Some(std::time::Instant::now());
        self.notify_state_change();
    }

    pub fn on_user_speech_end(&mut self, _text: &str) {
        if let Some(start) = self.turn_start_time.take() {
            self.user_turn_durations
                .push(start.elapsed().as_millis() as u64);
        }
        self.status = TurnStatus::Processing;
        self.current_turn = Some(TurnOwner::User);
        self.notify_state_change();
    }

    pub fn on_ai_speech_start(&mut self) {
        self.status = TurnStatus::Speaking;
        self.current_turn = Some(TurnOwner::Ai);
        self.is_interrupted = false;
        self.turn_start_time = Some(std::time::Instant::now());
        self.total_turns += 1;
        self.notify_state_change();
    }

    pub fn on_ai_speech_end(&mut self) {
        if let Some(start) = self.turn_start_time.take() {
            self.ai_turn_durations
                .push(start.elapsed().as_millis() as u64);
        }
        self.status = TurnStatus::Idle;
        self.current_turn = None;
        self.notify_state_change();
    }

    pub fn handle_barge_in(&mut self) {
        if self.status != TurnStatus::Speaking {
            return;
        }
        self.is_interrupted = true;
        self.interrupt_count += 1;
        if let Some(start) = self.turn_start_time.take() {
            self.ai_turn_durations
                .push(start.elapsed().as_millis() as u64);
        }
        self.status = TurnStatus::Listening;
        self.current_turn = Some(TurnOwner::User);
        self.turn_start_time = Some(std::time::Instant::now());
        self.notify_state_change();

        if let Some(cb) = &self.on_interrupt {
            cb();
        }
    }

    pub fn get_state(&self) -> TurnState {
        TurnState {
            status: self.status.as_str().to_string(),
            current_turn: self.current_turn.as_ref().map(|o| o.as_str().to_string()),
            is_interrupted: self.is_interrupted,
        }
    }

    pub fn get_metrics(&self) -> TurnTakingMetrics {
        TurnTakingMetrics {
            total_turns: self.total_turns,
            interrupt_count: self.interrupt_count,
            avg_user_turn_duration: average(&self.user_turn_durations),
            avg_ai_turn_duration: average(&self.ai_turn_durations),
        }
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.status = TurnStatus::Idle;
        self.current_turn = None;
        self.is_interrupted = false;
        self.turn_start_time = None;
        self.total_turns = 0;
        self.interrupt_count = 0;
        self.user_turn_durations.clear();
        self.ai_turn_durations.clear();
    }

    fn notify_state_change(&self) {
        if let Some(cb) = &self.on_state_change {
            cb(self.get_state());
        }
    }

    pub fn on_state_change(&mut self, callback: Box<dyn Fn(TurnState) + Send + Sync>) {
        self.on_state_change = Some(callback);
    }

    #[allow(dead_code)]
    pub fn on_interrupt(&mut self, callback: Box<dyn Fn() + Send + Sync>) {
        self.on_interrupt = Some(callback);
    }
}

fn average(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.iter().sum::<u64>() / values.len() as u64
}
