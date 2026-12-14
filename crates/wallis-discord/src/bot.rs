//! The Wallis brain loop: one thread consumes Discord events, asks the realtime agent, and executes its tool calls;
//! a second thread runs delegated jobs on the sandbox-free worker agent (sandboxing wraps `worker_program`).
use crate::{Incoming, Out};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wallis_core::agent::{Access, Agent};
use wallis_core::host::{Discord, Host};
use wallis_core::jobs::Jobs;
use wallis_core::schedule::{self, Reminders};
use wallis_core::participation::{classify, should_consider, Address, Mode, Participation, State, Turn};
use wallis_core::{pi_config, prompts};
use wallis_core::role::{Role, RoleConfig};
use wallis_core::stats::{log, secs, Stats};
use wallis_core::{speech, worker, media, tuning};

#[derive(Clone)]
pub struct BotConfig {
    pub pi_program: String,
    pub worker_program: String,
    pub data_dir: PathBuf,
    pub persona: String,
    pub realtime: RoleConfig,
    pub worker: RoleConfig,
    pub write_channels: Vec<String>,
    pub voice_text_channel: String,
    pub python: String,
    pub voice_participation: Participation,
    pub text_participation: Participation,
    /// Folders the confined worker needs to run from (Pi, the shell), and the shell itself.
    pub sandbox_read: Vec<PathBuf>,
    pub shell: PathBuf,
}

/// Speaks and posts for one guild on behalf of the host tools.
struct Sink<'a> { out: &'a Out, guild: u64, user: u64 }

impl Discord for Sink<'_> {
    fn scope(&mut self, guild: u64, user: u64) { self.guild = guild; self.user = user; }
    fn queue(&mut self, path: &std::path::Path, title: &str) -> Result<(), String> { self.out.queue(self.guild, self.user, path.to_path_buf(), title.into()) }
    fn queue_list(&mut self) -> Result<String, String> { Ok(self.out.queue_list(self.guild)) }
    fn skip_audio(&mut self) -> Result<(), String> { self.out.skip_audio(self.guild) }
    fn stop_audio(&mut self) -> Result<(), String> { self.out.stop_audio(self.guild) }
    fn volume(&mut self, percent: u32) -> Result<(), String> { self.out.volume(self.guild, percent) }
    fn say(&mut self, text: &str) -> Result<(), String> { self.out.speak(self.guild, text) }
    fn stop_speaking(&mut self) -> Result<(), String> { self.out.stop_speaking(self.guild); Ok(()) }
    fn message(&mut self, channel_id: &str, text: &str) -> Result<(), String> { self.out.message(channel_id.parse().map_err(|_| "Bad channel id")?, text) }
    fn file(&mut self, channel_id: &str, filename: &str, content: &str, text: &str) -> Result<(), String> { self.out.file(channel_id.parse().map_err(|_| "Bad channel id")?, filename, content, text) }
    fn history(&mut self, channel_id: &str, limit: u8) -> Result<String, String> { self.out.history(channel_id.parse().map_err(|_| "Bad channel id")?, limit) }
    fn join(&mut self, channel: Option<u64>) -> Result<u64, String> { self.out.join(self.guild, self.user, channel) }
    fn leave(&mut self) -> Result<(), String> { self.out.leave(self.guild) }
    fn voice_channel(&self) -> Option<u64> { self.out.voice_channel(self.guild) }
    fn pending_speech(&self) -> usize { self.out.pending_speech(self.guild) }
}

/// What the realtime agent is told for one event, led by the local time (`at`, unix seconds) so he always has a clock.
pub fn turn_prompt(at: i64, mode: Mode, channel: u64, speaker: &str, said: &str) -> String {
    let time = schedule::stamp(at);
    match mode {
        Mode::Voice => format!("[{time}] [voice transcript] {speaker}: {said}"),
        Mode::Text => format!("[{time}] [text channel {channel}] {speaker}: {said}"),
    }
}

/// Speech older than this is no longer worth answering even when it named him; the room has moved on.
const VOICE_STALE: Duration = Duration::from_secs(20);
/// The same for typed messages, which people expect answers to for longer.
const TEXT_STALE: Duration = Duration::from_secs(120);
/// The longest one realtime turn may run before it is stopped, so the conversation never waits behind it.
const TURN_LIMIT: Duration = Duration::from_secs(45);
/// Speech recognition runs on at most this many threads, and at most `STT_KEEP` utterances wait; the newest win.
// Parakeet uses a single HTTPServer; keep waiting audio here where it can still be superseded.
const STT_WORKERS: usize = 1;
const STT_KEEP: usize = 3;
/// A running turn takes at most this many steers, at least `STEER_GAP` apart; anything else waits for its own turn.
const MAX_STEERS: usize = 3;
const STEER_GAP: Duration = Duration::from_millis(1500);
/// Unanswered lines kept per call as context: how many, how old, and how long each may be.
const SKIP_KEEP: usize = 6;
const SKIP_AGE: Duration = Duration::from_secs(120);
const SKIP_CHARS: usize = 100;
const CUT_OFF: &str = "\n[playback] Someone talked over you. Your speech was cut off; they may have missed the end. Listen first. Don't resume automatically.";

/// The unix time an event arrived, so a delayed turn shows when things were actually said.
fn arrived(at: Instant) -> i64 { schedule::now() - at.elapsed().as_secs() as i64 }

/// One transcribed utterance and when the speaker stopped talking.
struct Line { at: Instant, user: u64, speaker: String, said: String }

/// A line as the model reads it: how long ago, and how it addresses him.
pub struct Said { pub age: u64, pub speaker: String, pub said: String, pub address: Address }

/// Takes the transcripts from `queue` that may steer a turn answering in `call`, in the order they were said.
/// Utterances are transcribed in parallel, so a short one can finish before a longer one said earlier.
fn take_heard(queue: &mut Queue, guild: u64, call: Option<u64>) -> Vec<Line> {
    queue.later.extend(queue.rx.try_iter());
    let mut heard = Vec::new();
    queue.later.retain(|(at, event)| match event {
        Incoming::Heard { user, speaker, said, .. } if steers(event, guild, call) => { heard.push(Line { at: *at, user: *user, speaker: speaker.clone(), said: said.clone() }); false }
        _ => true,
    });
    heard.sort_by_key(|line| line.at);
    heard
}

/// Splits lines into those still worth answering, with how each addresses him, and those kept only as context:
/// acknowledgements, and anything older than `VOICE_STALE` even when it named him.
fn sift(lines: Vec<Line>, followup: impl Fn(u64) -> bool) -> (Vec<(Line, Address)>, Vec<Line>) {
    let (mut fresh, mut old) = (Vec::new(), Vec::new());
    for line in lines {
        let address = classify(&line.said, followup(line.user));
        if line.at.elapsed() > VOICE_STALE || address == Address::Backchannel { old.push(line) } else { fresh.push((line, address)) }
    }
    // A burst of short fragments must not become an arbitrarily large model request.
    let excess = fresh.len().saturating_sub(8);
    old.extend(fresh.drain(..excess).map(|(line, _)| line));
    (fresh, old)
}

/// Who the turn answers: the newest line that named him, else the newest follow-up, else the newest speaker.
fn requester(fresh: &[(Line, Address)]) -> Option<u64> {
    let rank = |address: &Address| match address { Address::Direct => 2, Address::Followup => 1, _ => 0 };
    fresh.iter().max_by_key(|(line, address)| (rank(address), line.at)).map(|(line, _)| line.user)
}

fn said_lines(fresh: &[(Line, Address)]) -> Vec<Said> {
    fresh.iter().map(|(line, address)| Said { age: line.at.elapsed().as_secs(), speaker: line.speaker.clone(), said: line.said.clone(), address: *address }).collect()
}

/// Recent lines he did not answer, per voice channel, so a later turn has the context without answering them.
type Skipped = std::collections::HashMap<u64, Vec<Line>>;

fn keep(skipped: &mut Skipped, channel: u64, lines: Vec<Line>) {
    if lines.is_empty() { return; }
    let list = skipped.entry(channel).or_default();
    list.extend(lines);
    list.retain(|line| line.at.elapsed() <= SKIP_AGE);
    list.sort_by_key(|line| line.at);
    let extra = list.len().saturating_sub(SKIP_KEEP);
    list.drain(..extra);
}

/// Takes (and forgets) the compact note for `channel`'s skipped lines.
fn recall(skipped: &mut Skipped, channel: u64) -> String {
    let lines: Vec<String> = skipped.remove(&channel).unwrap_or_default().into_iter().filter(|line| line.at.elapsed() <= SKIP_AGE)
        .map(|line| format!("{} ({}s ago): {}", line.speaker, line.at.elapsed().as_secs(), line.said.chars().take(SKIP_CHARS).collect::<String>())).collect();
    if lines.is_empty() { String::new() } else { format!("\n[heard earlier, not for you; context only] {}", lines.join("; ")) }
}

/// What he is still saying, and what to do about it when new speech arrives. Empty when nothing is queued.
fn playback_cue(pending: usize, direct: bool) -> String {
    if pending == 0 { return String::new(); }
    let advice = if pending >= wallis_core::host::MAX_QUEUED_SPEECH { "The queue is full. If they named you and changed course, call stop_speaking first; otherwise let it play and skip." }
        else if direct { "They named you: if what you are saying no longer fits, call stop_speaking before answering." }
        else { "If this makes it stale, call stop_speaking first; if it is not for you, call skip (skip leaves it playing)." };
    format!("\n[playback] You are still speaking: {pending} sentence{} queued. {advice}", if pending == 1 { "" } else { "s" })
}

/// Everything heard in the same moment as one message, in spoken order. Consecutive lines from one speaker with the same address join into one.
pub fn merge_voice(at: i64, heard: &[Said]) -> String {
    let mut lines: Vec<(&Said, String)> = Vec::new();
    for said in heard {
        match lines.last_mut() { Some((last, text)) if last.speaker == said.speaker && last.address == said.address => { text.push(' '); text.push_str(&said.said); } _ => lines.push((said, said.said.clone())) }
    }
    let mut out = format!("[{}] [voice transcript]", schedule::stamp(at));
    for (said, text) in lines {
        let tags: Vec<String> = [(said.address == Address::Direct).then(|| "named you".to_string()), (said.address == Address::Followup).then(|| "follow-up".to_string()), (said.age >= 3).then(|| format!("{}s ago", said.age))].into_iter().flatten().collect();
        let tags = if tags.is_empty() { String::new() } else { format!(" ({})", tags.join(", ")) };
        out.push_str(&format!("\n{}{tags}: {text}", said.speaker));
    }
    out
}

/// Utterances waiting for a free transcriber. Bounded: when speech outpaces transcription the oldest waits no longer.
struct Backlog<T> { running: usize, jobs: std::collections::VecDeque<T> }

impl<T> Backlog<T> {
    /// Queues `job`; returns the oldest job dropped to stay within `keep`, and whether the caller must start a worker.
    fn push(&mut self, job: T, workers: usize, keep: usize) -> (Option<T>, bool) {
        self.jobs.push_back(job);
        let dropped = if self.jobs.len() > keep { self.jobs.pop_front() } else { None };
        let spawn = self.running < workers;
        if spawn { self.running += 1; }
        (dropped, spawn)
    }
    /// The next job, oldest first; a worker that gets None is finished and stops counting as running.
    fn next(&mut self) -> Option<T> {
        let job = self.jobs.pop_front();
        if job.is_none() { self.running -= 1; }
        job
    }
}

struct Utterance { at: Instant, guild: u64, channel: u64, user: u64, speaker: String, pcm: Vec<i16> }

/// The realtime Pi: memory (Mnemosyne over MCP) plus Wallis' own tools, no shell or files.
pub fn spawn_realtime(config: &BotConfig) -> Result<Agent, String> { spawn_realtime_with(config, true, &format!("{}\nAllowed text output channel IDs: {}. Voice requests use output channel {}. Use those IDs for delegate, message and file.",prompts::realtime_prompt(&config.persona),config.write_channels.join(", "),config.voice_text_channel)) }

/// pi-persona's soul and trait files. Only the realtime Pi reads them; the one-off profile generator runs without the package.
fn write_persona(dir: &std::path::Path, persona: &str) -> Result<(), String> {
    std::fs::write(dir.join("SOUL.md"), persona).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("IDENTIFY.md"), "---\nname: Wallis\nemoji: 🎧\ndescription: A person hanging out in a Discord call and chat, not an assistant.\nopenness: 0.7\nconscientiousness: 0.5\nextraversion: 0.7\nagreeableness: 0.5\nneuroticism: 0.3\nformality: 0.2\nsarcasm: 0.5\n---\n").map_err(|e| e.to_string())
}

/// The same Pi, but with a caller-supplied system prompt (used by the one-off profile generator).
pub fn spawn_realtime_with(config: &BotConfig, persona: bool, system_prompt: &str) -> Result<Agent, String> {
    let dir = config.data_dir.join("pi").join("realtime");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let mcp = prompts::realtime_mcp(&config.python, &config.data_dir.join("memory").to_string_lossy());
    std::fs::write(dir.join("mcp.json"), mcp.to_string()).map_err(|error| error.to_string())?;
    if persona { write_persona(&dir, &config.persona)?; }
    let packages = if persona { pi_config::with_persona(&config.realtime.packages) } else { config.realtime.packages.clone() };
    // Every transcript that queued up arrives in one steer, not one model call each; failures retry quickly instead of
    // backing off for up to a minute while the room waits.
    pi_config::write_settings(&dir, &packages, serde_json::json!({ "steeringMode": "all", "followUpMode": "all",
        "retry": { "maxRetries": 2, "baseDelayMs": 500, "maxAgentDelayMs": 2000, "provider": { "maxRetries": 1, "maxRetryDelayMs": 2000 } } }))?;
    let cwd = config.data_dir.join("realtime-cwd");
    std::fs::create_dir_all(&cwd).map_err(|error| error.to_string())?;
    Agent::spawn(&config.pi_program, Role::Realtime, &config.realtime, &dir, system_prompt, &cwd, None)
}

fn names(members: &[(u64, String)]) -> String { if members.is_empty() { "nobody else".into() } else { members.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ") } }

/// The quiet note for a join, leave or move touching his call `mine`; None when it does not concern him.
fn presence_note(mine: u64, speaker: &str, from: u64, to: u64) -> Option<String> {
    if from == to { None } else if mine == to { Some(format!("{speaker} just joined the call; they did not hear anything said before.")) } else if mine == from { Some(format!("{speaker} left the call.")) } else { None }
}

/// Added to a voice turn: the full roster the first time he hears this call, then only what changed. Presence is who could hear something, never proof they heard earlier talk.
fn voice_context(channel: u64, members: &[(u64, String)], first: bool, notes: &[String]) -> String {
    if first { format!("\n[call] You are in voice channel {channel} with {}. Being in the call now does not mean someone heard what was said before they arrived.", names(members)) }
    else { notes.iter().map(|note| format!("\n[call] {note}")).collect() }
}

/// Added to a text turn while he is in a call: whether the author is in it, and that the reply belongs in the text channel.
fn text_context(voice: u64, members: &[(u64, String)], user: u64, channel: u64) -> String {
    let heard = if members.iter().any(|(id, _)| *id == user) { "They are in it, but being in it now does not mean they heard earlier call talk" } else { "They are NOT in it and heard none of the call" };
    format!("\n[call] You are also in voice channel {voice} with {}. The author of this text message: {heard}. Reply in this text channel with `message` (channelId {channel}) unless they ask you to speak. Make it make sense from this channel's own history: explain a call-only reference briefly and leave unrelated call talk out.", names(members))
}

/// Only speech from the call he is answering in (same guild and voice channel) may steer a running voice turn.
fn steers(event: &Incoming, guild: u64, call: Option<u64>) -> bool { matches!(event, Incoming::Heard { guild: g, channel, .. } if *g == guild && Some(*channel) == call) }

/// When Wallis last spoke up in one conversation (a voice or text channel id) and when he may next. Conversations never share a cooldown.
#[derive(Default)]
struct Convo { last_reply_at: Option<Instant>, last_reply_user: Option<u64>, next_consider_at: Option<Instant> }

struct Brain { config: BotConfig, out: Out, jobs: Jobs, reminders: Reminders, stats: Arc<Stats>, agent: Option<Agent>, convos: std::collections::HashMap<u64, Convo>, started: Instant, media: media::History, last_text_reply: Option<(u64, u64, Instant)>, speech_notes: std::collections::HashMap<u64, String>,
    /// Joins and leaves in his call not yet shown to him (per guild), and the voice channel whose roster he was last given.
    presence: std::collections::HashMap<u64, Vec<String>>, announced: std::collections::HashMap<u64, u64>,
    /// Typed lines folded into a newer message from the same channel (whether each named him), so a backlog is one turn.
    backlog: std::collections::HashMap<u64, Vec<(Instant, bool, String)>>,
    /// Recent voice lines he did not answer, per voice channel (never shared with text).
    skipped: Skipped,
    /// When the last realtime turn ended, and whether the context has been checked for compaction since.
    last_turn: Instant, compact_checked: bool }

/// A new voice transcript is delivered by whether the agent is busy: `steer` into the running turn, or a fresh `prompt`.
/// `rx` is read between Pi's events while it works; events that are not speech wait in `later` (with their arrival time) until the turn ends.
struct Queue<'a> { rx: &'a Receiver<(Instant, Incoming)>, later: Vec<(Instant, Incoming)> }

impl Brain {
    fn ms(&self, at: Instant) -> u64 { at.duration_since(self.started).as_millis() as u64 }

    fn agent(&mut self) -> Result<&mut Agent, String> {
        if self.agent.is_none() { let mut agent = spawn_realtime(&self.config)?; agent.limit = TURN_LIMIT; self.agent = Some(agent); }
        Ok(self.agent.as_mut().expect("agent just created"))
    }

    fn consider(&mut self, mode: Mode, convo: u64, user: u64, direct: bool) -> bool {
        let now = Instant::now();
        let convo = self.convos.get(&convo);
        let participation = if mode == Mode::Voice { self.config.voice_participation } else { self.config.text_participation };
        let turn = Turn { mode, user_id: &user.to_string(), direct, participation, speaking: false };
        let last_user = convo.and_then(|c| c.last_reply_user).map(|id| id.to_string());
        let state = State { follow_up_ms: tuning::current().follow_up_secs as u64 * 1000, pending: 0, next_consider_at_ms: convo.and_then(|c| c.next_consider_at).map(|at| self.ms(at)).unwrap_or(0), last_reply_at_ms: convo.and_then(|c| c.last_reply_at).map(|at| self.ms(at)).unwrap_or(0), last_reply_user: last_user.as_deref() };
        should_consider(&turn, &state, self.ms(now))
    }

    /// Whether `user` is who he just answered in `convo`, inside the follow-up window.
    fn followup(&self, convo: u64, user: u64) -> bool {
        let window = Duration::from_secs(tuning::current().follow_up_secs as u64);
        self.convos.get(&convo).is_some_and(|c| c.last_reply_user == Some(user) && c.last_reply_at.is_some_and(|at| at.elapsed() < window))
    }

    /// Everyone in his call right now (the voice channel and its members), if he is in one. Leaving a call forgets what he was told about it.
    fn roster(&mut self, guild: u64) -> Option<(u64, Vec<(u64, String)>)> {
        let Some(channel) = self.out.voice_channel(guild) else { self.announced.remove(&guild); self.presence.remove(&guild); return None };
        Some((channel, self.out.voice_members(channel)))
    }

    fn voice_prompt_context(&mut self, guild: u64) -> String {
        let Some((channel, members)) = self.roster(guild) else { return String::new() };
        let notes = self.presence.remove(&guild).unwrap_or_default();
        let first = self.announced.insert(guild, channel) != Some(channel);
        voice_context(channel, &members, first, &notes)
    }

    fn text_prompt_context(&mut self, guild: u64, user: u64, channel: u64) -> String {
        self.roster(guild).map(|(voice, members)| text_context(voice, &members, user, channel)).unwrap_or_default()
    }

    /// `origin`: the text channel this turn answers (0 in the voice call). It decides who may steer the turn and where delayed work lands.
    fn respond(&mut self, guild: u64, user: u64, mut prompt: String, images: &[media::Image], origin: u64, queue: &mut Queue) {
        // Only the call he is answering in may steer a voice turn; a text turn is never steered by what is said aloud.
        let steer_channel = if origin == 0 { self.out.voice_channel(guild) } else { None };
        let convo = if origin != 0 { origin } else { steer_channel.unwrap_or(0) };
        if let Some(note) = self.speech_notes.remove(&guild) { prompt.push_str(&format!("\n[speech recovery] {note}")); }
        // Take the agent out for the turn so the host can borrow the job store at the same time.
        let mut agent = match self.agent() { Ok(_) => self.agent.take().expect("agent present"), Err(error) => return log("error", format!("realtime agent unavailable: {error}")) };
        let (out, write_channels) = (self.out.clone(), self.config.write_channels.clone());
        agent.limit = if steer_channel.is_some() { Duration::from_secs(15) } else { TURN_LIMIT };
        let mut sink = Sink { out: &out, guild, user };
        let mut host = Host { discord: &mut sink, jobs: &self.jobs, reminders: &self.reminders, guild, user, write_channels, skipped: false, origin, profile: self.config.data_dir.join("profile.json") };
        let (stats, started) = (self.stats.clone(), Instant::now());
        // Several people talk at once in a fast room: fresh lines arrive as ONE steer, tagged by how they address him and with what
        // he is still saying. Stale lines and acknowledgements are kept as context, and a turn takes few steers so it can end.
        let follow = self.convos.get(&convo).map(|c| (c.last_reply_user, c.last_reply_at)).unwrap_or_default();
        let window = Duration::from_secs(tuning::current().follow_up_secs as u64);
        let follows = |user: u64| follow.0 == Some(user) && follow.1.is_some_and(|at| at.elapsed() < window);
        let skipped = &mut self.skipped;
        let (mut steered, mut last_steer) = (0usize, None::<Instant>);
        let mut steer = || {
            if steer_channel.is_none() || steered >= MAX_STEERS || last_steer.is_some_and(|at| at.elapsed() < STEER_GAP) { return vec![]; }
            let lines = take_heard(queue, guild, steer_channel);
            if lines.is_empty() { return vec![]; }
            let interrupted = out.runtime.block_on(out.music.resume_speech(guild, lines.iter().map(|line| line.at).max().unwrap()));
            let (fresh, old) = sift(lines, follows);
            keep(skipped, steer_channel.unwrap_or(0), old);
            if fresh.is_empty() { return vec![]; }
            (steered, last_steer) = (steered + 1, Some(Instant::now()));
            let direct = fresh.iter().any(|(_, address)| *address == Address::Direct);
            let mut text = merge_voice(schedule::now(), &said_lines(&fresh));
            if interrupted { text.push_str(CUT_OFF); }
            text.push_str(&playback_cue(out.pending_speech(guild), direct));
            stats.steered(); log("steer", text.replace('\n', " ⏎ "));
            vec![text]
        };
        let where_ = if origin != 0 { format!("text {origin}") } else { format!("voice {}", steer_channel.unwrap_or(0)) };
        log("turn", format!("start ({where_}, {} images, {} chars) {}", images.len(), prompt.len(), prompt.replace('\n', " ⏎ ")));
        let left = std::cell::Cell::new(false);
        let mut spoke = false;
        let result = agent.turn_with_images(&prompt, images, Duration::from_secs(60), &mut steer, &mut |call| {
            // What he decided, in his words: what he says and posts, and what he hands to the worker.
            let arg = |key: &str| call.args.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
            match call.tool.as_str() {
                "say" => log("say", arg("text")),
                "message" => log("message", format!("#{} {}", arg("channelId"), arg("text"))),
                "delegate" => log("job", format!("delegated: {}", arg("task"))),
                "run_mod" => log("mod", format!("/{} {}", arg("name"), call.args.get("options").map(|o| o.to_string()).unwrap_or_default())),
                _ => {}
            }
            if call.tool == "leave_call" { left.set(true); }
            let output = matches!(call.tool.as_str(), "say" | "message" | "file");
            let result = host.handle(call);
            spoke |= output && !result.starts_with("Failed:");
            result
        }, &mut |_| {});
        drop(host);
        // Leaving and later rejoining, even the same channel, is a new call: he is told the roster again.
        if left.get() { self.skipped.remove(&convo); self.announced.remove(&guild); self.presence.remove(&guild); }
        stats.turn(started.elapsed().as_millis() as u64, result.is_ok());
        log("turn", format!("end {} {}{}", secs(started.elapsed()), if spoke { "replied" } else { "silent" }, result.as_ref().err().map(|e| format!(" — {e}")).unwrap_or_default()));
        (self.last_turn, self.compact_checked) = (Instant::now(), false);
        match result {
            Ok(_) => { self.agent = Some(agent); }
            // A turn stopped for running too long settled normally, so Pi keeps the conversation.
            Err(error) => { if error.contains("too long") { self.agent = Some(agent); } else { log("error", "realtime agent restarts on the next turn"); } }
        }
        if spoke {
            let now = Instant::now();
            self.convos.insert(convo, Convo { last_reply_at: Some(now), last_reply_user: Some(user), next_consider_at: Some(now + Duration::from_secs(tuning::current().cooldown_secs.into())) });
        }
    }

    /// Once he has been quiet for a while, summarises a large context now rather than in the middle of someone's turn.
    fn compact_when_idle(&mut self) {
        if self.out.songbird.iter().next().is_some() || self.compact_checked || self.last_turn.elapsed() < Duration::from_secs(30) { return; }
        self.compact_checked = true;
        let Some(agent) = self.agent.as_mut() else { return };
        let usage = agent.command("get_session_stats", Duration::from_secs(5)).ok().and_then(|stats| stats.get("contextUsage").cloned()).unwrap_or_default();
        let (tokens, percent) = (usage["tokens"].as_f64().unwrap_or(0.0), usage["percent"].as_f64().unwrap_or(0.0));
        // Every turn re-reads the whole context, so a long one slows every reply even far below the model's limit.
        if tokens < 100_000.0 && percent < 60.0 { return; }
        log("compact", format!("idle: {tokens:.0} tokens ({percent:.0}% of the context window)"));
        let started = Instant::now();
        match agent.command("compact", Duration::from_secs(120)) {
            Ok(result) => log("compact", format!("done in {}: {} → {} tokens", secs(started.elapsed()), result["tokensBefore"], result["estimatedTokensAfter"])),
            Err(error) => log("error", format!("compaction: {error}")),
        }
    }

    /// Yield between delayed turns. Leave the rest in SQLite while live voice is waiting.
    fn deliver_due(&mut self, queue: &mut Queue) -> Result<(), String> {
        queue.later.extend(queue.rx.try_iter());
        if queue.later.iter().any(|(_, event)| matches!(event, Incoming::Heard { .. })) { return Ok(()); }
        let now = schedule::now();
        if let Some(reminder) = self.reminders.take_due(now)? {
            log("remind", &reminder.note);
            let prompt = reminder.prompt(now, self.out.voice_channel(reminder.guild), &self.config.write_channels);
            self.respond(reminder.guild, reminder.user, prompt, &[], reminder.origin, queue);
        } else if let Some(job) = self.jobs.take_finished()? {
            log("job", format!("{} {} back to Wallis", job.id, job.status));
            let call = self.out.voice_channel(job.guild);
            let origin = if job.origin == 0 && !job.same_call(call) { job.channel_id.parse().map_err(|_| "Invalid job channel")? } else { job.origin };
            let prompt = job.prompt(now, call, &self.config.write_channels);
            self.respond(job.guild, job.user, prompt, &[], origin, queue);
        }
        Ok(())
    }

    fn handle(&mut self, at: Instant, event: Incoming, queue: &mut Queue) {
        match event {
            Incoming::SpeechFailed { guild, text, tuning: failed, generation, retried, error } => {
                // Ignore failures from speech that was deliberately stopped, including stale queued errors.
                if self.out.speech_generation(guild) != generation { return; }
                log("error", format!("speech: {error}"));
                self.out.stop_speaking(guild);
                if !retried {
                    let saved = tuning::recover(&self.config.data_dir, &failed);
                    let note = format!("Speech failed ({error}). Safe speech settings were restored unless you already changed them. The failed sentence is being retried once. Do not repeat the failed tuning.{}", saved.err().map(|e| format!(" Recovery is live but could not be saved: {e}")).unwrap_or_default());
                    self.speech_notes.insert(guild, note);
                    if self.out.speak_retry(guild, &text, true).is_ok() { return; }
                }
                let channel = std::iter::once(&self.config.voice_text_channel).chain(&self.config.write_channels).find(|id| self.config.write_channels.contains(id) && id.parse::<u64>().is_ok()).and_then(|id| id.parse::<u64>().ok());
                let delivered = if let Some(channel) = channel {
                    let message: Vec<char> = format!("Voice playback is unavailable. Here is what I was saying:\n{text}").chars().collect();
                    message.chunks(1900).try_for_each(|chunk| self.out.message(channel, &chunk.iter().collect::<String>()))
                } else { Err("No allowed text output channel is configured.".into()) };
                let delivery = match delivered { Ok(()) => "The failed reply was sent to an allowed text channel.".to_string(), Err(error) => { log("error", format!("speech text fallback: {error}")); format!("Text fallback also failed: {error}") } };
                self.speech_notes.insert(guild, format!("Speech failed even after recovery. {delivery} Use message for now; do not keep trying say or the failed tuning."));
            }
            Incoming::Text { guild, channel, message, user, speaker, said, direct, mut media, reply } => {
                log("typed", format!("#{channel} {speaker}: {said}{}{}", if media.is_empty() { String::new() } else { format!(" [+{} media]", media.len()) }, if direct { " [named]" } else { "" }));
                self.media.remember(channel, message, user, &media);
                // A newer message from this channel is already waiting: fold this one into it, so a backlog becomes one turn.
                queue.later.extend(queue.rx.try_iter());
                if media.is_empty() && queue.later.iter().any(|(_, event)| matches!(event, Incoming::Text { channel: c, .. } if *c == channel)) {
                    log("merge", format!("#{channel} {speaker}: newer message waiting; folded into it"));
                    return self.backlog.entry(channel).or_default().push((at, direct, format!("{speaker}: {said}")));
                }
                // A folded line outlives its turn only briefly: if the newer message was not answered, it is not raised later.
                let earlier: Vec<_> = self.backlog.remove(&channel).unwrap_or_default().into_iter().filter(|(when, ..)| when.elapsed() <= TEXT_STALE).collect();
                let direct = direct || earlier.iter().any(|(_, named, _)| *named);
                if !direct && at.elapsed() > TEXT_STALE { return log("stale", format!("#{channel} dropped after waiting {}: {speaker}: {said}", secs(at.elapsed()))); }
                // An upload immediately after Wallis answered is a follow-up, including in mentions-only mode.
                let follow_up = !media.is_empty() && self.last_text_reply.is_some_and(|(last_channel, last_user, at)| last_channel == channel && last_user == user && at.elapsed() < Duration::from_secs(120));
                if !self.consider(Mode::Text, channel, user, direct || follow_up) { return log("pass", format!("#{channel} cooling down; not answering")); }
                let media_started = Instant::now();
                if said.contains("https://") {
                    let refreshed = self.out.media(channel, message);
                    if !refreshed.is_empty() { media = refreshed; self.media.remember(channel, message, user, &media); }
                }
                let (source_message, sources) = if media.is_empty() {
                    self.media.resolve(channel, user, reply, &said).unwrap_or_else(|| {
                        reply.map(|id| (id, self.out.media(channel, id))).unwrap_or((message, vec![]))
                    })
                } else { (message, media) };
                let mut prompt = turn_prompt(arrived(at), Mode::Text, channel, &speaker, &said);
                if !earlier.is_empty() { prompt = format!("[earlier in text channel {channel}, while you were busy]\n{}\n{prompt}", earlier.into_iter().map(|(.., line)| line).collect::<Vec<_>>().join("\n")); }
                let mut images = Vec::new();
                let frame_limit = (12 / sources.len().max(1)).min(6);
                for (index, source) in sources.iter().enumerate() {
                    let remaining = Duration::from_secs(20).saturating_sub(media_started.elapsed());
                    if remaining.is_zero() { prompt.push_str("\n[remaining media unavailable: the turn's 20 second media budget was exhausted]"); break; }
                    let first = images.len() + 1;
                    match media::prepare(&self.config.python, source, frame_limit, remaining) {
                        Ok(prepared) => {
                            let status = if prepared.images.is_empty() { "unavailable".to_string() } else { format!("image inputs {first}–{}", first + prepared.images.len() - 1) };
                            prompt.push_str(&format!("\n[media {} from message {source_message}; {status}] {}", index + 1, prepared.note));
                            images.extend(prepared.images);
                        }
                        Err(error) => prompt.push_str(&format!("\n[media {} from message {source_message} unavailable] {error}", index + 1)),
                    }
                }
                if !sources.is_empty() { log("media", format!("{} items → {} frames in {}", sources.len(), images.len(), secs(media_started.elapsed()))); }
                prompt.push_str(&self.text_prompt_context(guild, user, channel));
                let before = self.convos.get(&channel).and_then(|c| c.last_reply_at);
                self.respond(guild, user, prompt, &images, channel, queue);
                let after = self.convos.get(&channel).and_then(|c| c.last_reply_at);
                if after != before { self.last_text_reply = after.map(|at| (channel, user, at)); }
            }
            Incoming::MediaUpdate { channel, message, user, media } => self.media.remember(channel, message, user, &media),
            Incoming::MediaDelete { channel, messages } => self.media.forget(channel, &messages),
            // Transcription happens as audio arrives (`Bot::send`), so this thread only ever waits on the agent.
            Incoming::Voice { .. } => {}
            Incoming::Heard { guild, channel, user, speaker, said } => {
                if self.out.voice_channel(guild) != Some(channel) { return; }
                // Everything fresh that piled up while the last turn ran is heard together, in the order it was said.
                let mut lines = vec![Line { at, user, speaker, said }];
                lines.extend(take_heard(queue, guild, Some(channel)));
                lines.sort_by_key(|line| line.at);
                let interrupted = self.out.runtime.block_on(self.out.music.resume_speech(guild, lines.last().unwrap().at));
                let (fresh, old) = sift(lines, |user| self.followup(channel, user));
                if !old.is_empty() { log("stale", format!("voice {channel}: {} lines kept as context only (stale or acknowledgements)", old.len())); }
                keep(&mut self.skipped, channel, old);
                let Some(user) = requester(&fresh) else { return };
                let direct = fresh.iter().any(|(_, address)| *address == Address::Direct);
                if fresh.len() > 1 { log("merge", format!("voice {channel}: {} lines heard together", fresh.len())); }
                if !self.consider(Mode::Voice, channel, user, direct) {
                    log("pass", format!("voice {channel} cooling down; not answering"));
                    return keep(&mut self.skipped, channel, fresh.into_iter().map(|(line, _)| line).collect());
                }
                let mut prompt = merge_voice(schedule::now(), &said_lines(&fresh));
                if interrupted { prompt.push_str(CUT_OFF); }
                prompt.push_str(&recall(&mut self.skipped, channel));
                prompt.push_str(&playback_cue(self.out.pending_speech(guild), direct));
                prompt.push_str(&self.voice_prompt_context(guild));
                self.respond(guild, user, prompt, &[], 0, queue);
            }
            Incoming::Presence { guild, speaker, from, to, .. } => {
                // A quiet note for his next voice turn: never a greeting, never an interruption.
                let Some(note) = self.out.voice_channel(guild).and_then(|mine| presence_note(mine, &speaker, from, to)) else { return };
                let notes = self.presence.entry(guild).or_default();
                notes.push(note);
                if notes.len() > 8 { notes.remove(0); }
            }
            Incoming::Mod { guild, channel, user, name, options, token } => {
                log("mod", format!("/{name} {options} (slash command)"));
                let (out, config) = (self.out.clone(), self.config.clone());
                // Downloads must not block live conversation or other interactions.
                std::thread::spawn(move || {
                    let result = (|| {
                        let jobs = Jobs::open(&config.data_dir.join("jobs.sqlite").to_string_lossy())?;
                        let reminders = Reminders::open(&config.data_dir.join("jobs.sqlite").to_string_lossy())?;
                        let mut sink = Sink { out: &out, guild, user };
                        let mut host = Host { discord: &mut sink, jobs: &jobs, reminders: &reminders, guild, user, write_channels: vec![channel.to_string()], skipped: false, origin: channel, profile: config.data_dir.join("profile.json") };
                        wallis_core::mods::run(&config.data_dir, &name, serde_json::json!({"options":options,"guild":guild.to_string(),"user":user.to_string(),"channel":channel.to_string()}), &mut |call| host.handle(call))
                    })();
                    if let Err(error) = out.reply_mod(&token, &result.unwrap_or_else(|e| format!("Failed: {e}"))) { log("error", error); }
                });
            }
            Incoming::Ready { .. } => {}
        }
    }
}

/// The running brain and worker threads. Dropping it stops them (the worker after its current job).
pub struct Bot { sender: Sender<(Instant, Incoming)>, pub stats: Arc<Stats>, stop: Arc<AtomicBool>, stt: Arc<Mutex<Backlog<Utterance>>> }

/// The next waiting utterance; the lock is released before it is transcribed.
fn next_utterance(stt: &Mutex<Backlog<Utterance>>) -> Option<Utterance> { stt.lock().unwrap_or_else(|e| e.into_inner()).next() }

impl Bot {
    /// Hands a Discord event to the brain, stamped with when it arrived. Speech is transcribed on at most `STT_WORKERS` threads,
    /// in parallel with whatever the brain is doing; it keeps the time the person stopped talking and the newest `STT_KEEP` waiting win.
    pub fn send(&self, event: Incoming) {
        let (at, sender) = (Instant::now(), self.sender.clone());
        let Incoming::Voice { guild, channel, user, speaker, pcm } = event else { let _ = sender.send((at, event)); return };
        let (dropped, spawn) = self.stt.lock().unwrap_or_else(|e| e.into_inner()).push(Utterance { at, guild, channel, user, speaker, pcm }, STT_WORKERS, STT_KEEP);
        if let Some(old) = dropped { log("stale", format!("stt busy: dropped {}'s oldest waiting utterance ({} audio)", old.speaker, secs(Duration::from_millis(old.pcm.len() as u64 / 96)))); }
        if !spawn { return; }
        let stt = self.stt.clone();
        std::thread::spawn(move || while let Some(Utterance { at, guild, channel, user, speaker, pcm }) = next_utterance(&stt) {
            if at.elapsed() > VOICE_STALE { continue; }
            let audio = Duration::from_millis(pcm.len() as u64 / 96);
            match speech::transcribe(&pcm) {
                Ok(said) if !said.is_empty() => { log("heard", format!("{speaker} ({} audio, stt {}): {said}", secs(audio), secs(at.elapsed()))); let _ = sender.send((at, Incoming::Heard { guild, channel, user, speaker, said })); }
                Ok(_) => log("heard", format!("{speaker} ({} audio, stt {}): no words", secs(audio), secs(at.elapsed()))),
                Err(error) => log("error", format!("stt: {error}")),
            }
        });
    }
}

impl Drop for Bot {
    fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); }
}

/// Starts the brain and worker threads. Feed Discord events into `Bot::sender`.
pub fn start(config: BotConfig, out: Out) -> Result<Bot, String> {
    std::fs::create_dir_all(&config.data_dir).map_err(|error| error.to_string())?;
    let db = config.data_dir.join("jobs.sqlite").to_string_lossy().to_string();
    // Interrupted jobs are marked failed and reach Wallis like any other finished job, so he tells the user.
    Jobs::open(&db)?.fail_interrupted()?;

    let (sender, receiver) = channel::<(Instant, Incoming)>();
    let (brain_config, brain_out, brain_db) = (config.clone(), out.clone(), db.clone());
    let stats = Arc::new(Stats::default());
    let brain_stats = stats.clone();
    std::thread::spawn(move || {
        let (Ok(jobs), Ok(reminders)) = (Jobs::open(&brain_db), Reminders::open(&brain_db)) else { return };
        let now = Instant::now();
        let mut brain = Brain { config: brain_config, out: brain_out, jobs, reminders, stats: brain_stats, agent: None, convos: Default::default(), started: now, media: media::History::default(), last_text_reply: None, speech_notes: Default::default(), presence: Default::default(), announced: Default::default(), backlog: Default::default(), skipped: Default::default(), last_turn: now, compact_checked: true };
        let mut queue = Queue { rx: &receiver, later: Vec::new() };
        // Waking once a second is the reminder clock; events still arrive immediately.
        // A panic while handling one event must not silently end this thread: he would look online but never answer again.
        loop {
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                match receiver.recv_timeout(Duration::from_secs(1)) {
                    Ok((at, event)) => brain.handle(at, event, &mut queue),
                    Err(RecvTimeoutError::Timeout) => brain.compact_when_idle(),
                    Err(RecvTimeoutError::Disconnected) => return false,
                }
                if let Err(error) = brain.deliver_due(&mut queue) { log("error", error); }
                // Live voice first, in spoken order; everything else after.
                queue.later.extend(queue.rx.try_iter());
                while !queue.later.is_empty() {
                    let i = queue.later.iter().position(|(_, event)| matches!(event, Incoming::Heard { .. })).unwrap_or(0);
                    let (at, next) = queue.later.remove(i);
                    brain.handle(at, next, &mut queue);
                }
                true
            }));
            match step { Ok(true) => {} Ok(false) => break, Err(_) => log("error", "realtime crashed handling an event (see runtime.log); carrying on") }
        }
    });

    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    std::thread::spawn(move || {
        let Ok(jobs) = Jobs::open(&db) else { return };
        let scratch = config.data_dir.join("worker-scratch");
        let dir = config.data_dir.join("pi").join("worker");
        while !worker_stop.load(Ordering::Relaxed) {
            let mut sink = Sink { out: &out, guild: 0, user: 0 };
            let mut start = || {

                let shell_bin = config.shell.parent().map(PathBuf::from).unwrap_or_default();
                let access = Access { read: config.sandbox_read.clone(), write: vec![scratch.clone(), dir.clone(), config.data_dir.join("mods"), config.data_dir.join("media")], path: vec![shell_bin] };
                Agent::spawn(&config.worker_program, Role::Worker, &config.worker, &dir, &prompts::worker_prompt(), &scratch, Some(&access))
            };
            match worker::run_next(&jobs, &mut sink, &mut start, Duration::from_secs(300), &config.data_dir) {
                Ok(Some(_)) => { if let Err(error) = out.set_commands() { log("error", error); } }
                Ok(None) => std::thread::sleep(Duration::from_secs(1)),
                Err(error) => { log("error", format!("worker: {error}")); std::thread::sleep(Duration::from_secs(5)); }
            }
        }
    });
    Ok(Bot { sender, stats, stop, stt: Arc::new(Mutex::new(Backlog { running: 0, jobs: Default::default() })) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(age: u64, speaker: &str, text: &str, address: Address) -> Said { Said { age, speaker: speaker.into(), said: text.into(), address } }
    fn line(at: Instant, user: u64, said: &str) -> Line { Line { at, user, speaker: format!("u{user}"), said: said.into() } }

    #[test]
    fn a_burst_of_voice_lines_becomes_one_message() {
        let merged = merge_voice(0, &[said(0, "Jake", "so I was", Address::Open), said(0, "Jake", "saying", Address::Open), said(0, "Mia", "wait what", Address::Open), said(5, "Jake", "hey wallis never mind", Address::Direct)]);
        assert_eq!(merged, format!("[{}] [voice transcript]\nJake: so I was saying\nMia: wait what\nJake (named you, 5s ago): hey wallis never mind", schedule::stamp(0)));
    }

    #[test]
    fn stale_lines_and_acknowledgements_never_reach_the_model_even_when_they_named_him() {
        let now = Instant::now();
        let old = now - VOICE_STALE - Duration::from_secs(1);
        let (fresh, skipped) = sift(vec![line(old, 1, "hey wallis"), line(now, 2, "mhm"), line(now, 3, "what do you think"), line(now, 1, "yeah")], |user| user == 1);
        assert_eq!(fresh.iter().map(|(l, a)| (l.user, *a)).collect::<Vec<_>>(), [(3, Address::Open), (1, Address::Followup)]);
        assert_eq!(skipped.iter().map(|l| l.user).collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn the_requester_is_who_named_him_then_who_he_just_answered_then_the_newest() {
        let now = Instant::now();
        let later = now + Duration::from_millis(5);
        assert_eq!(requester(&[(line(now, 1, ""), Address::Direct), (line(later, 2, ""), Address::Open)]), Some(1));
        assert_eq!(requester(&[(line(now, 1, ""), Address::Followup), (line(later, 2, ""), Address::Open)]), Some(1));
        assert_eq!(requester(&[(line(now, 1, ""), Address::Open), (line(later, 2, ""), Address::Open)]), Some(2));
        assert_eq!(requester(&[]), None);
    }

    #[test]
    fn crowded_call_keeps_the_latest_speech_in_one_bounded_prompt() {
        let now = Instant::now();
        let (fresh, old) = sift((1..=100).map(|n| line(now, n, "hello")).collect(), |_| false);
        assert_eq!((fresh.len(), old.len(), requester(&fresh)), (8, 92, Some(100)));
    }

    #[test]
    fn skipped_context_is_compact_bounded_per_call_and_shown_once() {
        let mut skipped = Skipped::default();
        keep(&mut skipped, 7, (0..9).map(|n| line(Instant::now(), 1, &format!("{n} {}", "x".repeat(300)))).collect());
        keep(&mut skipped, 8, vec![line(Instant::now(), 2, "elsewhere")]);
        let note = recall(&mut skipped, 7);
        assert_eq!(note.matches("u1 (").count(), SKIP_KEEP);
        assert!(note.starts_with("\n[heard earlier, not for you") && !note.contains("elsewhere") && !note.contains("0 xxx") && note.len() < SKIP_KEEP * (SKIP_CHARS + 30) + 60);
        assert_eq!(recall(&mut skipped, 7), "", "shown once");
        assert!(recall(&mut skipped, 8).contains("elsewhere"));
    }

    #[test]
    fn playback_cues_say_what_to_do_about_queued_speech() {
        assert_eq!(playback_cue(0, true), "");
        assert!(playback_cue(1, false).contains("1 sentence queued") && playback_cue(1, false).contains("skip (skip leaves it playing)"));
        assert!(playback_cue(2, true).contains("named you") && playback_cue(2, true).contains("stop_speaking"));
        assert!(playback_cue(2, false).contains("queue is full"));
    }

    #[test]
    fn transcription_is_bounded_and_the_newest_utterances_win() {
        let mut stt = Backlog { running: 0, jobs: Default::default() };
        let mut pushed = (0..6).map(|n| stt.push(n, 2, 3)).collect::<Vec<_>>();
        assert_eq!(pushed.iter().filter(|(_, spawn)| *spawn).count(), 2, "never more than two workers");
        assert_eq!(pushed.drain(..).filter_map(|(dropped, _)| dropped).collect::<Vec<_>>(), [0, 1, 2], "the oldest are dropped");
        assert_eq!((stt.next(), stt.next(), stt.next(), stt.next()), (Some(3), Some(4), Some(5), None));
        assert_eq!(stt.running, 1);
        assert!(stt.push(7, 2, 3).1, "a finished worker frees a slot");
    }

    #[test]
    fn prompts_tell_the_agent_where_the_message_came_from() {
        let time = schedule::stamp(0);
        assert_eq!(turn_prompt(0, Mode::Voice, 1, "Jake", "hi"), format!("[{time}] [voice transcript] Jake: hi"));
        assert_eq!(turn_prompt(0, Mode::Text, 42, "Jake", "hi"), format!("[{time}] [text channel 42] Jake: hi"));
    }

    fn voice(guild: u64, channel: u64) -> Incoming { Incoming::Heard { guild, channel, user: 1, speaker: "A".into(), said: "hi".into() } }

    #[test]
    fn a_text_author_outside_the_call_is_told_and_pointed_at_the_text_channel() {
        let members = vec![(1, "Jake".to_string())];
        let outside = text_context(7, &members, 2, 42);
        assert!(outside.contains("NOT in it") && outside.contains("channelId 42") && outside.contains("Jake"));
        let inside = text_context(7, &members, 1, 42);
        assert!(inside.contains("They are in it") && inside.contains("does not mean they heard") && !inside.contains("NOT in it"));
        assert!(text_context(7, &[], 2, 42).contains("nobody else"));
    }

    #[test]
    fn joins_leaves_and_moves_only_matter_for_his_call() {
        assert!(presence_note(7, "Mia", 0, 7).unwrap().contains("Mia just joined") && presence_note(7, "Mia", 7, 0).unwrap().contains("Mia left"));
        assert!(presence_note(7, "Mia", 7, 9).unwrap().contains("left") && presence_note(7, "Mia", 9, 7).unwrap().contains("joined"), "a move is a leave or a join from his side");
        assert_eq!((presence_note(7, "Mia", 8, 9), presence_note(7, "Mia", 7, 7), presence_note(7, "Mia", 0, 0)), (None, None, None));
    }

    #[test]
    fn the_roster_comes_once_then_only_the_changes() {
        let members = vec![(1, "Jake".to_string()), (2, "Mia".to_string())];
        let first = voice_context(7, &members, true, &["Zed just joined the call.".into()]);
        assert!(first.contains("with Jake, Mia") && !first.contains("Zed"), "notes made before the first roster are folded into it");
        let later = voice_context(7, &members, false, &["Zed just joined the call; they did not hear anything said before.".into()]);
        assert!(later.contains("[call] Zed just joined") && !later.contains("with Jake"));
        assert_eq!(voice_context(7, &members, false, &[]), "");
    }

    #[test]
    fn queued_speech_is_taken_in_spoken_order_and_everything_else_waits() {
        let (sender, rx) = channel();
        let start = Instant::now();
        let heard = |channel, said: &str| Incoming::Heard { guild: 1, channel, user: 1, speaker: "A".into(), said: said.into() };
        // Transcription finished out of order: the later "two" was ready first.
        sender.send((start + Duration::from_millis(20), heard(7, "two"))).unwrap();
        sender.send((start, Incoming::Ready { bot_id: 1 })).unwrap();
        sender.send((start + Duration::from_millis(10), heard(7, "one"))).unwrap();
        sender.send((start, heard(8, "elsewhere"))).unwrap();
        let mut queue = Queue { rx: &rx, later: Vec::new() };
        let said = take_heard(&mut queue, 1, Some(7)).into_iter().map(|l| l.said).collect::<Vec<_>>();
        assert_eq!(said, ["one", "two"]);
        assert_eq!(queue.later.len(), 2, "other events and other calls wait for their own turn");
        assert!(take_heard(&mut queue, 1, None).is_empty(), "a text turn takes no speech");
    }

    #[test]
    fn only_speech_from_the_same_call_steers() {
        assert!(steers(&voice(1, 7), 1, Some(7)));
        assert!(!steers(&voice(1, 8), 1, Some(7)), "another voice channel");
        assert!(!steers(&voice(2, 7), 1, Some(7)), "another guild");
        assert!(!steers(&voice(1, 7), 1, None), "a text turn is never steered by speech");
        assert!(!steers(&Incoming::Ready { bot_id: 1 }, 1, Some(7)));
    }

    #[test]
    fn conversations_keep_separate_cooldowns() {
        let started = Instant::now();
        let mut convos: std::collections::HashMap<u64, Convo> = Default::default();
        convos.insert(7, Convo { last_reply_at: Some(started), last_reply_user: Some(1), next_consider_at: Some(started + Duration::from_secs(60)) });
        let ms = |at: Instant| at.duration_since(started).as_millis() as u64;
        let natural = |convo: u64, now: Instant| {
            let c = convos.get(&convo);
            let state = State { follow_up_ms: 0, pending: 0, next_consider_at_ms: c.and_then(|c| c.next_consider_at).map(ms).unwrap_or(0), last_reply_at_ms: 0, last_reply_user: None };
            should_consider(&Turn { mode: Mode::Text, user_id: "1", direct: false, participation: Participation::Natural, speaking: false }, &state, ms(now))
        };
        let soon = started + Duration::from_secs(5);
        assert!(!natural(7, soon), "cooling down where he just spoke");
        assert!(natural(42, soon), "a different channel is unaffected");
    }
}
