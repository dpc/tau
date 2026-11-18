{
  lib,
  runCommand,
  git,
  installer,
  source,
}:
let
  # Upstream's installer imports every skill. Keep this project's import limited
  # to the Linked Specs family listed in upstream's README.
  names = [
    "linked-specs"
    "linked-specs-bootstrapping"
    "linked-specs-claims"
    "linked-specs-claims-verification"
    "linked-specs-grooming"
    "linked-specs-review"
    "linked-specs-updating"
  ];
  skills = runCommand "linked-specs-skills" { } ''
    mkdir -p "$out/share/agents/skills" "$out/share/licenses/linked-specs-skills"
    for name in ${lib.escapeShellArgs names}; do
      test -f "${source}/skills/$name/SKILL.md"
      cp -R "${source}/skills/$name" "$out/share/agents/skills/"
    done
    cp ${source}/LICENSE "$out/share/licenses/linked-specs-skills/LICENSE"
  '';
in
{
  inherit skills;
  check =
    runCommand "linked-specs-skills-check"
      {
        nativeBuildInputs = [
          installer
          git
        ];
      }
      ''
        install_skills() {
          install-linked-specs-skills "${skills}/share/agents/skills"
        }
        git init -q "project with spaces"
        cd "project with spaces"
        printf '# keep\n/unrelated' > .git/info/exclude
        printf '# keep\n/unrelated\n' > expected-exclude
        printf '/.agents/skills/linked-specs-skills\n' >> expected-exclude
        install_skills
        test "$(readlink .agents/skills/linked-specs-skills)" = "${skills}/share/agents/skills"
        cmp expected-exclude .git/info/exclude
        mkdir -p .agents/skills/handwritten
        echo keep > .agents/skills/handwritten/SKILL.md
        # A previous managed target may already have been garbage-collected.
        rm .agents/skills/linked-specs-skills
        ln -s /nix/store/old-linked-specs-skills/share/agents/skills .agents/skills/linked-specs-skills
        (cd .agents/skills/handwritten && install_skills)
        install_skills
        test "$(readlink .agents/skills/linked-specs-skills)" = "${skills}/share/agents/skills"
        cmp expected-exclude .git/info/exclude
        test "$(cat .agents/skills/handwritten/SKILL.md)" = keep
        find -L .agents/skills/linked-specs-skills -name SKILL.md -printf '%h\n' |
          sed 's|.*/||' | sort > actual
        printf '%s\n' ${lib.escapeShellArgs names} | sort > expected
        cmp expected actual
        rm .agents/skills/linked-specs-skills
        mkdir .agents/skills/linked-specs-skills
        echo keep > .agents/skills/linked-specs-skills/SKILL.md
        if install_skills; then
          echo "installer replaced a handwritten directory" >&2
          exit 1
        fi
        test "$(cat .agents/skills/linked-specs-skills/SKILL.md)" = keep
        rm .agents/skills/linked-specs-skills/SKILL.md
        rmdir .agents/skills/linked-specs-skills
        ln -s handwritten .agents/skills/linked-specs-skills
        if install_skills; then
          echo "installer replaced a handwritten symlink" >&2
          exit 1
        fi
        test "$(readlink .agents/skills/linked-specs-skills)" = handwritten
        cmp expected-exclude .git/info/exclude
        touch "$out"
      '';
}
