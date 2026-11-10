{
  lib,
  runCommand,
  writeShellApplication,
  coreutils,
  git,
  gnugrep,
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
  install = writeShellApplication {
    name = "install-linked-specs-skills";
    runtimeInputs = [
      coreutils
      git
      gnugrep
    ];
    text = ''
      root="$(git rev-parse --show-toplevel)"
      target="$root/.agents/skills/linked-specs-skills"
      if [ -L "$target" ]; then
        case "$(readlink "$target")" in
          /nix/store/*-linked-specs-skills/share/agents/skills) ;;
          *) echo "refusing to replace unrelated symlink: $target" >&2; exit 1 ;;
        esac
      elif [ -e "$target" ]; then
        echo "refusing to replace non-symlink: $target" >&2
        exit 1
      fi
      mkdir -p "$(dirname "$target")"
      ln -sfnT "${skills}/share/agents/skills" "$target"
      exclude="$(git -C "$root" rev-parse --path-format=absolute --git-path info/exclude)"
      mkdir -p "$(dirname "$exclude")"
      touch "$exclude"
      pattern="/.agents/skills/linked-specs-skills"
      if ! grep -Fxq "$pattern" "$exclude"; then
        if [ -s "$exclude" ] && [ -n "$(tail -c 1 "$exclude")" ]; then
          printf '\n' >> "$exclude"
        fi
        printf '%s\n' "$pattern" >> "$exclude"
      fi
    '';
  };
in
{
  inherit skills install;
  check =
    runCommand "linked-specs-skills-check"
      {
        nativeBuildInputs = [
          install
          git
        ];
      }
      ''
        git init -q project
        cd project
        mkdir -p .agents/skills/handwritten
        echo keep > .agents/skills/handwritten/SKILL.md
        printf '# keep\n/unrelated' > .git/info/exclude
        printf '# keep\n/unrelated\n' > expected-exclude
        printf '/.agents/skills/linked-specs-skills\n' >> expected-exclude
        install-linked-specs-skills
        install-linked-specs-skills
        cmp expected-exclude .git/info/exclude
        test "$(cat .agents/skills/handwritten/SKILL.md)" = keep
        find -L .agents/skills/linked-specs-skills -name SKILL.md -printf '%h\n' |
          sed 's|.*/||' | sort > actual
        printf '%s\n' ${lib.escapeShellArgs names} | sort > expected
        cmp expected actual
        rm .agents/skills/linked-specs-skills
        mkdir .agents/skills/linked-specs-skills
        echo keep > .agents/skills/linked-specs-skills/SKILL.md
        if install-linked-specs-skills; then
          echo "installer replaced a handwritten directory" >&2
          exit 1
        fi
        test "$(cat .agents/skills/linked-specs-skills/SKILL.md)" = keep
        rm .agents/skills/linked-specs-skills/SKILL.md
        rmdir .agents/skills/linked-specs-skills
        ln -s handwritten .agents/skills/linked-specs-skills
        if install-linked-specs-skills; then
          echo "installer replaced a handwritten symlink" >&2
          exit 1
        fi
        test "$(readlink .agents/skills/linked-specs-skills)" = handwritten
        cmp expected-exclude .git/info/exclude
        touch "$out"
      '';
}
