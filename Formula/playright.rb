class Playright < Formula
  desc "Dual-engine agent-native browser runtime and @crewkit/playright test runner"
  homepage "https://github.com/karibew/Playright"
  version "0.4.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-apple-darwin.tar.gz"
      sha256 "4ac98c551c47db97719e5771ffadafe5529d353e5455adb4187037ff470a956d"
    end
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-apple-darwin.tar.gz"
      sha256 "c44ceb5a76ea386aef2901d0895a159514e7c14ae639823e1bc989268a08332a"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "8bdc01826eb0ceb15d2583db7b8d2e79ab85b8e03af1857587660195fe450334"
    end
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "862d1b45411e4e6508cf6bded460202fe8a014b9e60170fa9a0b9cd7a633f39c"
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
