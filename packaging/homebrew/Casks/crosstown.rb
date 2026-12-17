# Placeholder until the first release: the sha256 values are zeros, so it cannot install.
# packaging/homebrew/cask.py writes the real file from a release folder.
cask "crosstown" do
  arch arm: "arm64", intel: "x64"

  version "0.1.0"
  sha256 arm:   "0000000000000000000000000000000000000000000000000000000000000000",
         intel: "0000000000000000000000000000000000000000000000000000000000000000"

  url "https://github.com/crosstown-sh/crosstown/releases/download/v#{version}/Crosstown-macOS-#{arch}.zip",
      verified: "github.com/crosstown-sh/crosstown/"
  name "Crosstown"
  desc "Queue builds and tests from coding agents across machines and CI"
  homepage "https://crosstown.sh/"

  livecheck do
    url :url
    strategy :github_latest
  end

  app "Crosstown.app"
  # The same link the app's Terminal link makes: xt finds xtd beside it in the app.
  binary "#{appdir}/Crosstown.app/Contents/MacOS/xt"

  uninstall quit: "io.crosstown.tray"

  # Paths from the code: the config and state directories (shims live in
  # state) and the login service, which xt names after a hash of the state path.
  zap trash: [
    "~/.config/crosstown",
    "~/.local/state/crosstown",
    "~/Library/LaunchAgents/io.crosstown.xtd.*.plist",
  ]

  caveats <<~EOS
    Before you uninstall, turn off anything you set up from the app:
      xt setup xtd --uninstall
      xt shims off
      /Applications/Crosstown.app/Contents/MacOS/xt-tray --unlink-xt
    `brew uninstall --zap` also deletes your settings and run history.
  EOS
end
