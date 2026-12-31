//! A tmux server of a test's own, for what odla does with panes.

use std::time::{Duration, Instant};

use super::*;

/// Several odlas start and wait for each other here.
const PATIENCE: Duration = Duration::from_secs(20);
/// The pane that a test starts with.
pub const MAIN: &str = "%0";

pub struct Tmux {
    pub home: Home,
}

impl Tmux {
    /// With an odla in the first pane, ready for a prompt.
    pub fn new(settings: &str) -> Self {
        Self::with(Home::new(&format!("show_results = true {settings}")))
    }

    pub fn with(home: Home) -> Self {
        let command = home.interactive(&[]);
        Self::start(home, &command)
    }

    /// When the odla in the first pane ends, that says OVER and starts another after
    /// Enter, with the arguments in the file `more` too.
    pub fn start(home: Home, command: &Command) -> Self {
        let tmux = Self::raw(home, command);
        tmux.status(MAIN, "ready");
        tmux
    }

    /// Without waiting for it.
    pub fn raw(home: Home, command: &Command) -> Self {
        let tmux = Self { home };
        let again = format!("while :; do \"$@\" $(cat '{}' 2>/dev/null); stty sane; echo OVER; read _; done", tmux.home.path("more").display());
        let mut server = tmux.command();
        server.args(["-f", "/dev/null", "new-session", "-d", "-x", "180", "-y", "50", "-n", "main", "sh", "-c", &again, "sh"]);
        // Which commands in panes have only from odla, not from the server.
        server.args(["env", "ONLY_HERE=it's here"]).arg(command.get_program()).args(command.get_args());
        server.env_clear().envs(command.get_envs().filter_map(|(name, value)| Some((name, value?)))).env("SHELL", "/bin/sh");
        assert!(server.current_dir(command.get_current_dir().unwrap()).status().unwrap().success());
        tmux
    }

    fn command(&self) -> Command {
        let mut command = Command::new(real("tmux"));
        // A pane has the PATH of who opens it.
        command.arg("-S").arg(self.home.path("tmux")).env("PATH", self.home.programs()).env_remove("TMUX").env_remove("TMUX_PANE");
        command
    }

    /// What tmux prints when it is told this.
    pub fn x(&self, arguments: &[&str]) -> String {
        let output = self.command().args(arguments).output().unwrap();
        String::from_utf8_lossy(&output.stdout).trim_end().to_owned()
    }

    /// Another odla, in a window of its own: its pane.
    pub fn open(&self, dir: &str, arguments: &[&str]) -> String {
        let command = self.home.interactive(arguments);
        let dir = self.home.path(dir);
        let mut all = vec!["new-window", "-d", "-P", "-F", "#{pane_id}", "-c", dir.to_str().unwrap(), command.get_program().to_str().unwrap()];
        all.extend(command.get_args().map(|argument| argument.to_str().unwrap()));
        self.x(&all)
    }

    /// A terminal of a user who looks at it.
    pub fn attach(&self) -> Term {
        let mut command = self.command();
        command.arg("attach").env("TERM", "xterm-256color");
        let term = Term::spawn(command, 182, 52);
        term.until("tmux shows the pane", |grid| grid.screen().contains("glm-5.3-flash 1M "));
        term
    }

    /// The same in another tmux, which knows all that the first one draws.
    pub fn view(&self) -> Tmux {
        let home = Home::new("");
        // tmux refuses to start in itself otherwise.
        let mut command = Command::new("env");
        command.args(["-u", "TMUX", "tmux", "-S"]).arg(self.home.path("tmux")).arg("attach").current_dir(home.path("work"));
        command.envs(home.command(&[]).get_envs().filter_map(|(name, value)| Some((name, value?))));
        let view = Self::raw(home, &command);
        view.until("tmux shows the pane", || view.text(MAIN).contains("glm-5.3-flash 1M "));
        view
    }

    /// `odla "<prompt>"`, as in a pane: it ends by itself.
    pub fn once(&self, prompt: &str) {
        let (place, pane) = (self.x(&["display-message", "-p", "#{socket_path},#{pid},0"]), self.x(&["new-window", "-d", "-P", "-F", "#{pane_id}", "sh"]));
        let mut command = self.home.command(&[prompt]);
        command.env("ODLA_MODEL", "openrouter/z-ai/glm-5.3-flash").env("TMUX", place).env("TMUX_PANE", pane);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    pub fn say(&self, pane: &str, text: &str) {
        self.x(&["send-keys", "-t", pane, "-l", text]);
        self.keys(pane, &["Enter"]);
    }

    /// Keys, by the names that tmux has for them.
    pub fn keys(&self, pane: &str, keys: &[&str]) {
        self.x(&[&["send-keys", "-t", pane], keys].concat());
    }

    /// All that a pane has shown.
    pub fn text(&self, pane: &str) -> String {
        self.x(&["capture-pane", "-p", "-J", "-t", pane, "-S", "-"])
    }

    /// How many lines of a pane have this text.
    pub fn count(&self, pane: &str, text: &str) -> usize {
        self.text(pane).lines().filter(|line| line.contains(text)).count()
    }

    pub fn option(&self, pane: &str, name: &str) -> String {
        self.x(&["show-options", "-pqv", "-t", pane, name])
    }

    /// The panes for which this format of tmux holds.
    pub fn panes(&self, filter: &str) -> Vec<String> {
        self.x(&["list-panes", "-a", "-f", filter, "-F", "#{pane_id}"]).lines().map(ToOwned::to_owned).collect()
    }

    /// Those that an odla opened.
    pub fn of(&self, owner: &str) -> Vec<String> {
        self.panes(&format!("#{{==:#{{@odla_owner}},{owner}}}"))
    }

    /// Wait, and fail with all that the panes have otherwise.
    #[track_caller]
    pub fn until(&self, what: &str, is: impl Fn() -> bool) {
        let end = Instant::now() + PATIENCE;
        while !is() {
            if Instant::now() > end {
                let all: String = self.panes("1").iter().map(|pane| format!("--- {pane}: {}\n{}\n", self.option(pane, "@pi_agent_status"), self.text(pane))).collect();
                panic!("{what}\n{all}");
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    /// Wait until as many lines of a pane have each text as is said.
    #[track_caller]
    pub fn shows(&self, pane: &str, counts: &[(&str, usize)]) {
        self.until(&format!("{pane}: lines that have each text: want {counts:?}"), || {
            let text = self.text(pane);
            counts.iter().all(|(part, want)| text.lines().filter(|line| line.contains(part)).count() == *want)
        });
    }

    /// Wait for what a pane says of itself, seen or not.
    #[track_caller]
    pub fn status(&self, pane: &str, want: &str) {
        self.until(&format!("{pane} is {want}"), || self.option(pane, "@pi_agent_status").replace("done-unseen", "ready") == want);
    }

    /// Wait until a pane has so many replies and does nothing.
    #[track_caller]
    pub fn replied(&self, pane: &str, replies: usize) {
        self.shows(pane, &[("LAST-LINE", replies)]);
        self.status(pane, "ready");
    }

    /// Wait until a pane has replied to the last line with `text`, and does nothing.
    #[track_caller]
    pub fn answered(&self, pane: &str, text: &str) {
        self.until(&format!("{pane} replies after: {text}"), || self.text(pane).rsplit_once(text).is_some_and(|(_, after)| after.contains("LAST-LINE")));
        self.status(pane, "ready");
    }

    #[track_caller]
    pub fn logs(&self, text: &str, want: usize) {
        self.until(&format!("the sessions have {want} times: {text}"), || self.home.logged(text) == want);
    }
}

impl Drop for Tmux {
    fn drop(&mut self) {
        self.x(&["kill-server"]);
    }
}
