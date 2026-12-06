// The public roadmap: ROADMAP.md (engineering detail) and ACHIEVEMENTS.md (what shipped, with commits), in plain words.
// Keep the three in step when something ships or moves.
export type Area = 'Mac' | 'Phone' | 'AI' | 'Voice' | 'Platform';
export type Stage = 'shipped' | 'now' | 'next' | 'later';
export interface Item { title: string; text: string; areas: Area[]; icon: string }

export const AREAS: Area[] = ['Mac', 'Phone', 'AI', 'Voice', 'Platform'];

export const STAGES: { id: Stage; title: string; lead: string }[] = [
  { id: 'shipped', title: 'Shipped', lead: 'In the app today.' },
  { id: 'now', title: 'In progress', lead: 'Being built right now.' },
  { id: 'next', title: 'Next', lead: 'Planned, in this order.' },
  { id: 'later', title: 'Later', lead: 'Bigger steps further out.' },
];

export const ROADMAP: Record<Stage, Item[]> = {
  shipped: [
    { icon: '🦀', title: 'A native Rust agent for macOS', areas: ['Mac'],
      text: 'A ground-up rewrite of the PhoneBox desktop agent: about 25 MB of memory instead of 117 MB, under 1% CPU while streaming, and fully compatible with its phone app.' },
    { icon: '📱', title: 'The Android phone app', areas: ['Phone'],
      text: 'HyperDeck’s own companion app, with pinned-certificate pairing over Wi-Fi, automatic USB connection, dictation, haptics and kiosk mode.' },
    { icon: '🤖', title: 'AI sessions and approvals', areas: ['AI'],
      text: 'Claude Code, Codex, Cursor, Warp, OpenCode and more on the phone, with Allow, Always and Deny for their requests and quota rings for your plans.' },
    { icon: '🦞', title: 'OpenClaw and realtime voice', areas: ['AI', 'Voice'],
      text: 'OpenClaw sessions, transcripts, approvals and cron, plus full-duplex Voice Talk you can interrupt mid-sentence.' },
    { icon: '🧑‍🎤', title: 'A voice avatar', areas: ['Voice'],
      text: 'A painted character and rigged 3D (VRM) characters that blink, lip-sync, sleep and move while they think and work. Import your own in Settings.' },
    { icon: '🎵', title: 'Now Playing, audio and the Dock', areas: ['Mac'],
      text: 'Built-in Now Playing for any app with synced lyrics, input and output switching, and a Dock widget to launch, focus and hide apps.' },
    { icon: '📦', title: 'Signed releases and a one-line installer', areas: ['Platform'],
      text: 'Signed Mac and Android builds, nightly builds from main, SHA-256 checksums, and a background agent that keeps running across updates.' },
    { icon: '🪟', title: 'A native Settings window', areas: ['Mac'],
      text: 'A real Mac window in the style of System Settings: glass that follows your appearance and accent, settings that save themselves with Undo, and a first-run setup.' },
    { icon: '🌐', title: 'This website and the live demo', areas: ['Platform'],
      text: 'hyperdeck.site, with the real panel running in your browser on sample data.' },
  ],
  now: [
    { icon: '🚀', title: 'The first stable release with the Mac app', areas: ['Platform', 'Mac'],
      text: 'A tagged release with the DMG, the zip and the Homebrew cask, so everyone gets the native window and setup without the preview build.' },
    { icon: '🎙️', title: 'Realtime voice polish', areas: ['Voice'],
      text: 'Spoken answers to typed prompts during a live voice session, spoken replies that don’t end a Gemini session, and lip-sync checked end to end on 3D characters.' },
  ],
  next: [
    { icon: '🧾', title: 'Approvals with diff previews', areas: ['AI'],
      text: 'See exactly what an agent wants to change before you approve it, and allow a session for ten minutes at a time.' },
    { icon: '🧱', title: 'The agent wall', areas: ['AI'],
      text: 'One card per running agent with its current step, time, tokens and cost, a Stop button, and a buzz when one needs you.' },
    { icon: '📈', title: 'Quota forecasts', areas: ['AI'],
      text: 'Quota rings that tell you when you’ll hit the limit at today’s pace, not just how much is left.' },
    { icon: '📞', title: 'Meeting mode', areas: ['Mac'],
      text: 'Notices Zoom, Meet or Teams and shows mute, camera, leave, a timer and your next meeting.' },
    { icon: '🔽', title: 'A menu bar popover', areas: ['Mac'],
      text: 'Connection status, active AI sessions and quick page jumps from the menu bar icon, without opening Settings.' },
    { icon: '🔄', title: 'Updates from inside the app', areas: ['Platform'],
      text: 'HyperDeck checks for a new version, verifies it and updates itself.' },
    { icon: '🎭', title: 'A livelier avatar', areas: ['Voice'],
      text: 'Animation clips for greetings and gestures, expressions that follow the reply, and a different character per phone.' },
  ],
  later: [
    { icon: '📲', title: 'iPhone and iPad', areas: ['Phone'],
      text: 'The panel on iOS and iPadOS, connecting peer to peer without a shared Wi-Fi network or over USB, with Live Activities and StandBy for approvals and Now Playing.' },
    { icon: '🧩', title: 'A widget SDK and sharing', areas: ['Platform'],
      text: 'Build your own widgets from a template, share pages and themes, and push values from any script with a documented API.' },
    { icon: '🪟', title: 'Windows and Linux', areas: ['Platform'],
      text: 'Agents for Windows and Linux, with Settings that follow Fluent and desktop-portal themes.' },
    { icon: '✅', title: 'Notarized Mac builds', areas: ['Mac'],
      text: 'No more “Open Anyway” on first launch, once the project has an Apple Developer ID.' },
  ],
};
