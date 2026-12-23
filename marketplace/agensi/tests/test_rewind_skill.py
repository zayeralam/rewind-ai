import importlib.util
import unittest
from pathlib import Path


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "rewind_skill.py"
SPEC = importlib.util.spec_from_file_location("rewind_skill", SCRIPT)
rewind_skill = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(rewind_skill)


class ReplayCommandTests(unittest.TestCase):
    def test_quotes_paths_with_spaces(self):
        self.assertEqual(
            rewind_skill.quote_replay_command(
                ["python", "agent folder/agent.py", "--label", "Ada Lovelace"]
            ),
            'python "agent folder/agent.py" --label "Ada Lovelace"',
        )

    def test_escapes_quotes_and_backslashes(self):
        self.assertEqual(
            rewind_skill.quote_replay_command(["python", 'folder/a"b.py']),
            'python "folder/a\\"b.py"',
        )

    def test_rejects_shell_operators(self):
        for value in ("agent.py;whoami", "$(whoami)", "a|b", "a&&b"):
            with self.subTest(value=value):
                with self.assertRaises(rewind_skill.SkillError):
                    rewind_skill.quote_replay_command(["python", value])

    def test_rejects_control_characters(self):
        with self.assertRaises(rewind_skill.SkillError):
            rewind_skill.quote_replay_command(["python", "agent.py\nwhoami"])

    def test_splits_command_with_flags_and_quoted_paths(self):
        parsed = rewind_skill.shlex.split(
            'python "agent folder/agent.py" --model local-test',
            posix=True,
        )
        self.assertEqual(
            parsed,
            ["python", "agent folder/agent.py", "--model", "local-test"],
        )

    def test_rejects_unterminated_command_quotes(self):
        with self.assertRaises(ValueError):
            rewind_skill.shlex.split('python "unterminated', posix=True)


if __name__ == "__main__":
    unittest.main()
