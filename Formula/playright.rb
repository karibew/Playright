class Playright < Formula
  desc "Dual-engine (Chromium CDP + native macOS WebKit) agent-native browser runtime and @playright/test runner"
  homepage "https://github.com/karibew/PlayRight"
  version "0.3.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/karibew/PlayRight/releases/download/v#{version}/playright-aarch64-apple-darwin.tar.gz"
    end
    on_intel do
      url "https://github.com/karibew/PlayRight/releases/download/v#{version}/playright-x86_64-apple-darwin.tar.gz"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/karibew/PlayRight/releases/download/v#{version}/playright-x86_64-unknown-linux-gnu.tar.gz"
    end
    on_arm do
      url "https://github.com/karibew/PlayRight/releases/download/v#{version}/playright-aarch64-unknown-linux-gnu.tar.gz"
    end
  end

  def install
    bin.install "bin/playright"
    bin.install "bin/playright-webkit" if File.exist?("bin/playright-webkit")
    (pkgshare/"sdk/test").install Dir["sdk/test/*"]
    (pkgshare/"skills/playright").install "skills/playright/SKILL.md" if File.exist?("skills/playright/SKILL.md")
  end

  test do
    assert_match "playright #{version}", shell_output("#{bin}/playright --version")
  end
end
