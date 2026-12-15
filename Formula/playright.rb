class Playright < Formula
  desc "Dual-engine agent-native browser runtime and @crewkit/playright test runner"
  homepage "https://github.com/karibew/Playright"
  version "0.8.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-apple-darwin.tar.gz"
      sha256 "464250e202adf16482fa2bbafb64dd065098a001e35a24ffb4b44d7a2a09ac17"
    end
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-apple-darwin.tar.gz"
      sha256 "298df7faf07d7e31d5bb429915525ff1d03b7f28956a8187e4489c052cec45de"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "1053b3beac1a0a177eef9b0d3dec1db5e55ba0c4aa4c8ffb35f1d9a72f7ca3c8"
    end
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "3dacd57f109ff1ecaa57244ac7a58870929202b9ee7ab3b9d8aaae7b97105ff6"
    end
  end

  head do
    url "https://github.com/karibew/Playright.git", branch: "main"
    depends_on "node" => :build
    depends_on "rust" => :build
    uses_from_macos "swift" => :build
  end

  def install
    if build.head?
      system "node", "packages/test/scripts/build.mjs"
      system "cargo", "build", "--release"
      bin.install "target/release/playright"
      bin.install "target/release/playright-webkit" if File.exist?("target/release/playright-webkit")
      (pkgshare/"sdk/test").install "packages/test/package.json"
      (pkgshare/"sdk/test").install "packages/test/test.js" if File.exist?("packages/test/test.js")
      (pkgshare/"sdk/test").install "packages/test/test.d.ts" if File.exist?("packages/test/test.d.ts")
      (pkgshare/"sdk/test/bin").install "packages/test/bin/playright.mjs" if File.exist?("packages/test/bin/playright.mjs")
      (pkgshare/"sdk/test/dist").install Dir["packages/test/dist/*"]
      (pkgshare/"sdk/test/src").install Dir["packages/test/src/*"]
      (pkgshare/"skills/playright").install "skills/playright/SKILL.md" if File.exist?("skills/playright/SKILL.md")
    else
      bin.install "bin/playright"
      bin.install "bin/playright-webkit" if File.exist?("bin/playright-webkit")
      (pkgshare/"sdk/test").install Dir["sdk/test/*"]
      (pkgshare/"skills/playright").install "skills/playright/SKILL.md" if File.exist?("skills/playright/SKILL.md")
    end
    chmod 0755, pkgshare/"sdk/test/bin/playright.mjs" if File.exist?(pkgshare/"sdk/test/bin/playright.mjs")
  end

  test do
    assert_match "playright #{version}", shell_output("#{bin}/playright --version")
  end
end
