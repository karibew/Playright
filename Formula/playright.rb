class Playright < Formula
  desc "Dual-engine agent-native browser runtime and @crewkit/playright test runner"
  homepage "https://github.com/karibew/Playright"
  version "0.3.16"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-apple-darwin.tar.gz"
      sha256 "c52b155c0473e2e1b65ac08207ba5d36001fd140a0b6d4da8c013a2c292c19b3"
    end
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-apple-darwin.tar.gz"
      sha256 "668d28f6569307437d0ed2766dcb5a07d2a9facec944da31b3718826617f9f04"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "a0a65f94692fe265cfc3fd6c9773c44ca7af758754aeb1b4dee09745bb03af64"
    end
    on_arm do
      url "https://github.com/karibew/Playright/releases/download/v#{version}/playright-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "68798be01499e334679ec10f2a5304b136106f21e9e9bf55066b99ec3ad99668"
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
