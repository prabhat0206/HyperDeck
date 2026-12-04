# Source of the cask published in prabhat0206/homebrew-tap. The release workflow copies it there with
# the release's version and zip checksum, and installs it on a CI runner as a smoke test.
cask "hyperdeck" do
  version "0.10.4"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"

  url "https://github.com/prabhat0206/HyperDeck/releases/download/v#{version}/HyperDeck-#{version}-macos-arm64.zip"
  name "HyperDeck"
  desc "Live desk panel and AI companion on a spare phone or tablet"
  homepage "https://github.com/prabhat0206/HyperDeck"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on arch: :arm64
  depends_on macos: :ventura

  app "HyperDeck.app"

  # HyperDeck is open source and not notarized (no paid Apple Developer account); its releases are
  # signed with a stable self-signed certificate and published with SHA-256 checksums.
  # Homebrew runs install steps in a sandbox that can neither load LaunchAgents nor open apps, so the
  # cask only clears quarantine; the first launch from Applications sets up the background agent.
  postflight_steps do
    run "/usr/bin/xattr", args: ["-dr", "com.apple.quarantine", "{{appdir}}/HyperDeck.app"], must_succeed: false
  end

  uninstall launchctl: "com.prabhat.hyperdeck.agent",
            quit:      "com.prabhat.hyperdeck",
            delete:    "~/Library/LaunchAgents/com.prabhat.hyperdeck.agent.plist"

  caveats <<~EOS
    Open HyperDeck once to start it:
      open -a HyperDeck
    It then runs in the background at login and opens Settings in your browser.
  EOS

  zap trash: [
    "~/Library/Application Support/HyperDeck",
    "~/Library/Caches/com.prabhat.hyperdeck",
    "~/Library/Logs/HyperDeck",
  ]
end
