class Playright < Formula
  desc "Dual-engine agent-native browser runtime and @crewkit/playright test runner"
  homepage "https://github.com/karibew/Playright"
  version "0.3.9"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-apple-darwin.tar.gz"
      sha256 "0e61140480fdbb197b0ddcae7bf2877eff72cf4a153ee7fcd38b81514da94262"
    end
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-apple-darwin.tar.gz"
      sha256 "d7ca0b5630d7c1a5aa12a0961549883904774018e2cb7916b17e88ff17959bdc"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "98d00841f56928ca2067c2e9c821e41a03dd6ff929cd2484bbe7447db5d11072"
    end
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "2ca06f10daf67762ec85d480934f4885d4716ec0a8e5e5b53c3df5a1221171ba"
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
