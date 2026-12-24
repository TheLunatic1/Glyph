cask "glyph" do
  version "3.0.8"
  sha256 "086cbf0b505cef63e1e7ae81db8145d9a76942dea6395670c7573213760a3505"

  url "https://github.com/TheLunatic1/Glyph/releases/download/v#{version}/Glyph-v#{version}-macos-universal.zip",
      verified: "github.com/TheLunatic1/Glyph/"
  name "Glyph"
  desc "SSH client with SFTP, containers, VNC over SSH and an MCP server"
  homepage "https://glyph.nratlabs.com/"

  livecheck do
    url :url
    strategy :github_latest
  end

  auto_updates true

  app "Glyph.app"
  # glyph-mcp is not linked: it looks for the app next to itself, so MCP clients
  # must use its path inside Glyph.app (Glyph writes that path itself).
  binary "#{appdir}/Glyph.app/Contents/MacOS/glyph-cli"

  # No `zap` stanza on purpose: Glyph's data folder holds the user's vault.

  caveats <<~EOS
    Glyph is not notarized by Apple, so macOS blocks the first launch. Allow it in
    System Settings > Privacy & Security > Open Anyway, or run:
      xattr -cr #{appdir}/Glyph.app
  EOS
end
