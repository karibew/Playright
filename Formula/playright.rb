class Playright < Formula
  desc "Dual-engine agent-native browser runtime and @playright/test runner"
  homepage "https://github.com/karibew/PlayRight"
  version "0.3.0"
  license "MIT"

  head do
    url "https://github.com/karibew/PlayRight.git", branch: "main"
    depends_on "node" => :build
    depends_on "rust" => :build
  end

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
    if build.head?
      system "node", "packages/test/scripts/build.mjs"
      system "cargo", "build", "--release", "--locked"
      bin.install "target/release/playright"
      bin.install "target/release/playright-webkit" if File.exist?("target/release/playright-webkit")
      (pkgshare/"sdk/test").install "packages/test/package.json"
      (pkgshare/"sdk/test/dist").install Dir["packages/test/dist/*"]
      (pkgshare/"sdk/test/src").install Dir["packages/test/src/*"]
      (pkgshare/"skills/playright").install "skills/playright/SKILL.md" if File.exist?("skills/playright/SKILL.md")
    else
      bin.install "bin/playright"
      bin.install "bin/playright-webkit" if File.exist?("bin/playright-webkit")
      (pkgshare/"sdk/test").install Dir["sdk/test/*"]
      (pkgshare/"skills/playright").install "skills/playright/SKILL.md" if File.exist?("skills/playright/SKILL.md")
    end
  end

  test do
    assert_match "playright #{version}", shell_output("#{bin}/playright --version")
  end
end
