class Playright < Formula
  desc "Dual-engine agent-native browser runtime and @crewkit/playright test runner"
  homepage "https://github.com/karibew/Playright"
  version "1.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-apple-darwin.tar.gz"
      sha256 "75a2be7451736335ea478c9d8b04a66b854b87f4b04d836250d7ce4dd398fa1d"
    end
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-apple-darwin.tar.gz"
      sha256 "357ee59c211061160a8ec454a215b762e40f23d1bf8d4ffac7fa37b5e8deafe0"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "ad8a98e52bb3ef5aae15e4ab99273553f32f25446925c7ca43b1c17dd3a83df3"
    end
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "5d5b90991af252a90f846c1fe3130689d2c01f3b249291a61de4b79a1e317d6f"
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
