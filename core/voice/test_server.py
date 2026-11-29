import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from zipfile import ZipFile

import server
from server import (
    analyze_for_tts,
    clean_for_tts,
    format_pane_announcement,
    normalize_spoken_targets,
    pane_job_label,
    sanitize_for_speech,
    send_to_pane,
)


class ApkMetadataTests(unittest.TestCase):
    def test_version_tracks_apk_replacement_and_legacy_builds(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            apk = Path(directory) / "app.apk"
            with patch.object(server, "APK_PATH", apk):
                self.assertFalse(server._apk_metadata()["available"])
                with ZipFile(apk, "w"):
                    pass
                legacy = server._apk_metadata()
                self.assertTrue(legacy["available"])
                self.assertNotIn("version_code", legacy)

                replacement = apk.with_suffix(".new")
                with ZipFile(replacement, "w") as archive:
                    archive.writestr(
                        "assets/rdreh-version.json",
                        '{"version_code":2,"version_name":"0.2.0"}',
                    )
                replacement.replace(apk)
                current = server._apk_metadata()
                self.assertEqual(current["version_code"], 2)
                self.assertEqual(current["version_name"], "0.2.0")
                self.assertEqual(current["sha256"], hashlib.sha256(apk.read_bytes()).hexdigest())


class TtsFormattingTests(unittest.TestCase):
    def test_pane_status_prefers_live_classification_and_structured_decisions(self):
        raw = {"workspaces": [{"index": 1, "panes": [
            {"id": 1, "agent": True, "state": "working", "center_status": "needs_input"},
            {"id": 2, "agent": True, "state": "idle", "center_status": "working"},
            {"id": 3, "agent": True, "state": "working", "needs_input": True},
        ]}]}
        with patch.object(server, "run_rdr", side_effect=[json.dumps(raw), "3 1 2"]):
            panes = server.fetch_panes("rdr", None)["panes"]
        self.assertEqual(["needs_input", "working", "needs_input"], [p["center_status"] for p in panes])
        self.assertEqual(["idle", "working", "idle"], [p["state"] for p in panes])

    def test_compact_all_uses_the_core_command(self):
        with patch.object(server, "run_rdr", return_value='{"sent":[2],"skipped":[3]}') as run:
            confirm = server.parse_and_execute_command("rdr", "work", "compact all", None, safety_mode=True)
            self.assertEqual("confirm", confirm["action"])
            run.assert_not_called()
            result = server.parse_and_execute_command("rdr", "work", "compact all", None, confirmed=True)
            run.assert_called_once_with("rdr", "work", ["compact-all"])
            self.assertEqual([2], result["sent"])
            self.assertEqual([3], result["skipped"])

    def test_pane_status_without_agent_hook(self) -> None:
        panes = [
            {"id": 1, "state": "unknown", "agent": True, "recent_output": True, "title": "Unknown",
             "launcher": "gemini"},
            {"id": 2, "state": "unknown", "agent": True, "recent_output": False},
            {"id": 3, "state": "idle", "agent": True, "recent_output": True},
        ]
        listing = json.dumps({"workspaces": [{"index": 1, "panes": panes}]})
        with patch.object(server, "run_rdr", side_effect=[listing, "3 1 2"]):
            results = server.fetch_panes("rdr", None)["panes"]
        self.assertEqual([p["state"] for p in results], ["working", "idle", "idle"])
        self.assertEqual(results[0]["title"], "")
        self.assertEqual(results[0]["launcher"], "Gemini")

    def test_folder_picker_and_allowlisted_spawn(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            (folder / "project with spaces").mkdir()
            (folder / ".hidden").mkdir()
            (folder / "file.txt").touch()
            with patch.object(server, "agent_executable", return_value="/host/bin/pi"):
                listing = server.browse_directories(tmp)
                self.assertEqual([child["name"] for child in listing["directories"]], ["project with spaces"])
                project = folder / "project with spaces"
                with patch.object(server, "run_rdr", return_value='{"pane":12,"workspace":3}') as rdr:
                    result = server.spawn_project_pane("rdr", None, project, "pi", 3)
                    self.assertEqual(result["pane"], 12)
                    rdr.assert_called_once_with(
                        "rdr", None, ["spawn", str(project), "--executable", "/host/bin/pi", "--workspace", "3"]
                    )
                    with self.assertRaisesRegex(ValueError, "Unknown agent"):
                        server.spawn_project_pane("rdr", None, project, "/bin/bash", None)

    def test_voice_launch_respects_scope_and_confirmation(self) -> None:
        with (
            patch.object(server, "fetch_panes", return_value={"panes": [], "workspaces": []}),
            patch.object(server, "resolve_spoken_directory", return_value=Path("/projects/demo")),
            patch.object(server, "spawn_project_pane", return_value={"ok": True, "action": "spawn"}) as spawn,
        ):
            phrase = "window two start Gemini in demo"
            result = server.parse_and_execute_command("rdr", None, phrase, None, safety_mode=True)
            self.assertEqual(result["action"], "confirm")
            spawn.assert_not_called()
            result = server.parse_and_execute_command("rdr", None, phrase, None, safety_mode=True, confirmed=True)
            self.assertEqual(result["action"], "spawn")
            spawn.assert_called_once_with("rdr", None, Path("/projects/demo"), "gemini", 2)

    def test_follow_up_stays_inside_existing_window(self) -> None:
        pane = {"id": 19, "workspace_index": 2, "ws_pane_num": 1, "focused": True}
        elsewhere = {"id": 10, "workspace_index": 1, "ws_pane_num": 3, "focused": True}
        state = {"panes": [elsewhere, pane], "workspaces": []}
        with patch.object(server, "fetch_panes", return_value=state), patch.object(server, "send_to_pane") as send:
            result = server.parse_and_execute_command("rdr", None, "window two rerun the tests", 10)
            self.assertEqual(result["pane"], 19)
            send.assert_called_once_with("rdr", None, 19, "rerun the tests", True)
            send.reset_mock()
            result = server.parse_and_execute_command("rdr", None, "window two pane three: rerun the tests", 10)
            self.assertFalse(result["ok"])
            send.assert_not_called()
            result = server.parse_and_execute_command(
                "rdr", None, "rerun the tests", None, view_mode="workspace", active_workspace=2
            )
            self.assertEqual(result["pane"], 19)

    def test_open_project_reuses_matching_window(self) -> None:
        project = Path("/projects/demo")
        pane = {"id": 19, "workspace_index": 2, "focused": True, "cwd": str(project)}
        state = {"panes": [pane], "workspaces": []}
        with (
            patch.object(server, "fetch_panes", return_value=state),
            patch.object(server, "resolve_spoken_directory", return_value=project),
            patch.object(server, "run_rdr") as run,
        ):
            result = server.parse_and_execute_command("rdr", None, "open project demo", None)
            self.assertEqual((result["action"], result["workspace_index"], result["pane"]), ("switch_view", 2, 19))
            run.assert_not_called()

    def test_detect_wrapped_permission_menu_with_keyboard_hints(self) -> None:
        raw = ("Approval required\n❯ 1. Allow this command\n"
               "only for this session\n  2. Reject\nEnter select · Esc cancel\n↑/↓ to move")
        result = analyze_for_tts(raw)
        self.assertEqual(result["kind"], "action")
        self.assertTrue(result["numbered_menu"])
        self.assertEqual(result["options"][0]["label"], "Allow this command only for this session")
        self.assertEqual(analyze_for_tts(raw + "\n● The task is complete.")["kind"], "finished")

    def test_list_decisions_includes_live_menu_while_agent_is_working(self) -> None:
        panes = [
            {"id": 7, "agent": True, "agent_num": 1, "workspace_index": 2, "state": "working"},
            {"id": 8, "agent": True, "agent_num": 2, "workspace_index": 1, "state": "idle"},
        ]
        with (
            patch.object(server, "fetch_panes", return_value={"panes": panes, "workspaces": []}),
            patch.object(server, "tail_pane", side_effect=[
                ("Approval required\n❯ 1. Yes\n2. No", None), ("All done.", None),
            ]),
        ):
            result = server.parse_and_execute_command("rdr", None, "which agents need me", None)
            self.assertEqual(result["action"], "list_decisions")
            self.assertIn("Agent 1, window 2.", result["spoken"])
            self.assertNotIn("Agent 2", result["spoken"])

    def test_completed_decision_and_tool_rows_stay_out_of_readback(self) -> None:
        raw = """Should I restart the service?
❯ 1. Yes
  2. No
• Ran git status --short
  └ Do you want to proceed?
```text
Please confirm this example.
```
● The service restarted. Use Shift+Tab to navigate the form.
? for shortcuts
❯ Type a message
"""
        result = analyze_for_tts(raw)
        self.assertEqual(result["kind"], "finished")
        self.assertEqual(result["options"], [])
        self.assertEqual(result["spoken"], "The service restarted. Use Shift Tab to navigate the form.")

    def test_read_decision_uses_filtered_pane_content(self) -> None:
        state = {"panes": [{"id": 7, "agent": True, "agent_num": 1, "state": "idle"}], "workspaces": []}
        with patch("server.fetch_panes", return_value=state), patch("server.tail_pane") as tail:
            tail.return_value = ("Should I restart?\n❯ 1. Yes\n2. No\nEsc to cancel", None)
            result = server.parse_and_execute_command("rdr", None, "read options from agent one", None)
            self.assertEqual(result["pane"], 7)
            self.assertEqual(result["spoken"], "Should I restart? Option 1: Yes. Option 2: No.")
            tail.return_value = ("The service restarted.", None)
            result = server.parse_and_execute_command("rdr", None, "what needs my input", 7)
            self.assertEqual(result["spoken"], "No decision pending for agent 1.")

    def test_structured_rdreh_reply_takes_precedence(self) -> None:
        with patch.object(server, "run_rdr", return_value=(
            '{"text":"Terminal shortcut text","agent_reply":'
            '{"kind":"decision","question":"Which file format?", "options":["CSV","JSON"]}}'
        )):
            text, reply = server.tail_pane("rdr", None, 7)
        result = server.analyze_pane_reply(text, reply)
        self.assertEqual(result["kind"], "action")
        self.assertFalse(result.get("numbered_menu", False))
        self.assertEqual(result["spoken"], "Which file format? Option 1: CSV. Option 2: JSON.")
        self.assertEqual(text, "Terminal shortcut text")

    def test_sanitize_removes_non_letter_symbols(self) -> None:
        raw = "● **Updated** `~/git/rdreh-voice/server.py` · 100% pass ✓ → ← ↓ ✻"
        cleaned = sanitize_for_speech(raw)
        self.assertNotIn("●", cleaned)
        self.assertNotIn("*", cleaned)
        self.assertNotIn("`", cleaned)
        self.assertNotIn("/", cleaned)
        self.assertNotIn("~", cleaned)
        self.assertNotIn("·", cleaned)
        self.assertNotIn("✓", cleaned)
        self.assertNotIn("→", cleaned)
        self.assertNotIn("✻", cleaned)
        self.assertIn("Updated", cleaned)
        self.assertIn("100%", cleaned)

    def test_permission_prompt_with_box_and_options(self) -> None:
        raw = """
╭──────────────────────────────────────────╮
│ Bash command                             │
│   rm -rf build/                          │
│ Do you want to proceed?                  │
│ ❯ 1. Yes                                 │
│   2. Yes, and don't ask again            │
│   3. No                                  │
╰──────────────────────────────────────────╯
  Esc to cancel · Tab to add additional instructions
"""
        res = analyze_for_tts(raw)
        self.assertEqual(res["kind"], "action")
        self.assertTrue(res["numbered_menu"])
        self.assertIn("Do you want to proceed?", res["spoken"])
        self.assertIn("Option 1: Yes.", res["spoken"])
        self.assertIn("Option 2: Yes, and don't ask again.", res["spoken"])
        self.assertIn("Option 3: No.", res["spoken"])
        self.assertNotIn("Esc to cancel", res["spoken"])
        self.assertNotIn("╭", res["spoken"])
        self.assertNotIn("❯", res["spoken"])

    def test_question_with_numbered_options(self) -> None:
        raw = """
I found two ways to store the state.
Which approach do you prefer?
1. SQLite - simple and local
2. JSON file - zero setup
3. In-memory only - fastest

❯
  ⏵⏵ auto mode on · shift+tab to cycle
"""
        res = analyze_for_tts(raw)
        self.assertEqual(res["kind"], "question")
        self.assertFalse(res["numbered_menu"])
        self.assertIn("Which approach do you prefer?", res["spoken"])
        self.assertIn("Option 1: SQLite, simple and local.", res["spoken"])
        self.assertIn("Option 2: JSON file, zero setup.", res["spoken"])
        self.assertIn("Option 3: In-memory only, fastest.", res["spoken"])
        self.assertNotIn("auto mode on", res["spoken"])

    def test_direct_question_without_options(self) -> None:
        raw = """
● I finished checking the logs. Should I restart the service now?
✻ Baked for 12s · done 12:44
────────────────────────────────────────
❯
"""
        res = analyze_for_tts(raw)
        self.assertEqual(res["kind"], "question")
        self.assertEqual(res["spoken"], "I finished checking the logs. Should I restart the service now?")

    def test_real_pane_action_request_strips_chrome(self) -> None:
        raw = """
  Ran 1 shell command

● Please do this now: unplug the MetroY Pro, plug it back into the same USB port, and start a short scan in Revo Metro for about 20–30 s.

✻ Baked for 2m 58s · done 12:44 · 1 shell still running

────────────────────────────────────────────────────────────────────────
❯ done, replugged and scanned
────────────────────────────────────────────────────────────────────────
  ⏵⏵ auto mode on · 1 shell · ← 1 agent · ↓ to manage
"""
        res = analyze_for_tts(raw)
        self.assertEqual(res["kind"], "action")
        self.assertIn("Please do this now:", res["spoken"])
        self.assertIn("20-30 s.", res["spoken"])
        self.assertNotIn("Baked for", res["spoken"])
        self.assertNotIn("auto mode on", res["spoken"])
        self.assertNotIn("replugged and scanned", res["spoken"])
        self.assertNotIn("Ran 1 shell command", res["spoken"])

    def test_normal_finished_output(self) -> None:
        raw = """
  Edited server.py
● All 12 unit tests passed. The voice assistant now filters TUI chrome cleanly.
✻ Worked for 45s · done 12:45
❯
  Bypass permissions on · esc to interrupt
"""
        res = analyze_for_tts(raw)
        self.assertEqual(res["kind"], "finished")
        self.assertEqual(
            res["spoken"],
            "All 12 unit tests passed. The voice assistant now filters TUI chrome cleanly.",
        )
        self.assertEqual(clean_for_tts(raw), res["spoken"])

    def test_pane_job_label(self) -> None:
        self.assertEqual(
            pane_job_label("/home/john/git/bci_projects/metroY", "~: agy - agy"),
            "in metroY",
        )
        self.assertEqual(
            pane_job_label("/home/john/git/rdreh-voice", "~/git/rdreh-voice - fish"),
            "in rdreh-voice",
        )
        self.assertEqual(
            pane_job_label("/home/john/git/bci_projects", "claude - Fix EEG filter"),
            "in bci projects, Fix EEG filter",
        )

    def test_announcement_formatting(self) -> None:
        self.assertEqual(
            format_pane_announcement(
                "Agent 1",
                "idle",
                {"kind": "question", "spoken": "Which one?"},
                job_label="in metroY",
            ),
            "Agent 1 in metroY is asking a question. Which one?",
        )
        self.assertEqual(
            format_pane_announcement(
                "Agent 2",
                "idle",
                {"kind": "action", "spoken": "Approve?"},
                job_label="in bci projects",
            ),
            "Agent 2 in bci projects needs action. Approve?",
        )
        self.assertEqual(
            format_pane_announcement(
                "Agent 3",
                "idle",
                {"kind": "finished", "spoken": "Tests passed."},
                job_label="in rdreh-voice",
            ),
            "Agent 3 in rdreh-voice finished. Tests passed. What are your actions?",
        )

    def test_normalize_spoken_targets(self) -> None:
        self.assertEqual(normalize_spoken_targets("tell agent one hello"), "tell agent 1 hello")
        self.assertEqual(normalize_spoken_targets("yes to agent two"), "yes to agent 2")
        self.assertEqual(normalize_spoken_targets("window three read pane four"), "window 3 read pane 4")

    def test_send_to_pane_splits_text_and_enter(self) -> None:
        calls: list[list[str]] = []

        def fake_run_rdr(_bin: str, _sess: str | None, args: list[str]) -> str:
            calls.append(args)
            return "ok"

        with patch.object(server, "run_rdr", side_effect=fake_run_rdr), patch.object(server.time, "sleep"):
            send_to_pane("rdr", None, 28, "- option 1", True)

        self.assertEqual(
            calls,
            [
                ["send", "--no-enter", "28", "--", "- option 1"],
                ["send", "28", ""],
            ],
        )

    def test_summarize_git_changes(self) -> None:
        fake_proc = unittest.mock.Mock(returncode=0, stdout=" M server.py\n?? notes.txt\n")
        with patch.object(server.subprocess, "run", return_value=fake_proc):
            out = server.summarize_git_changes("/home/john/git/rdreh-voice")
        self.assertEqual(out, "1 modified, 1 untracked in rdreh-voice: server.py, notes.txt.")

    def test_summarize_tokens(self) -> None:
        with patch.object(server, "run_rdr", return_value='{"today": {"total": 12345}}'):
            out = server.summarize_tokens("rdr")
        self.assertEqual(out, "Today's token usage is 12,345 tokens.")

    def test_new_voice_commands(self) -> None:
        fake_state = {
            "ok": True,
            "panes": [
                {
                    "id": 7,
                    "workspace_index": 1,
                    "pane_index": 0,
                    "agent_num": 1,
                    "agent": True,
                    "state": "idle",
                    "focused": True,
                    "cwd": "/home/john/git/rdreh-voice",
                    "job_label": "rdreh-voice",
                }
            ],
            "workspaces": [{"index": 1, "name": "agents", "active": True, "panes": [7]}],
            "counts": {"total": 1, "busy": 0, "finished": 1},
        }
        with patch.object(server, "fetch_panes", return_value=fake_state):
            rep = server.parse_and_execute_command("rdr", None, "repeat", 7)
            self.assertEqual(rep["action"], "repeat")

            foc = server.parse_and_execute_command("rdr", None, "focus agent one", 7)
            self.assertEqual(foc["action"], "focus")
            self.assertEqual(foc["pane"], 7)

            with patch.object(server, "summarize_tokens", return_value="Today's token usage is 100 tokens."):
                tok = server.parse_and_execute_command("rdr", None, "token usage", 7)
                self.assertEqual(tok["action"], "tokens")

            with patch.object(server, "summarize_git_changes", return_value="Working tree is clean in rdreh-voice."):
                chg = server.parse_and_execute_command("rdr", None, "what changed in agent 1", 7)
                self.assertEqual(chg["action"], "git_status")

    def test_strips_model_mode_footer_chrome(self) -> None:
        sample = (
            "All 13 tests passed.\n"
            "────────────────────────\n"
            "❯ \n"
            "  auto · Gemini 4 Hydrogen · medium\n"
        )
        res = analyze_for_tts(sample)
        self.assertEqual(res["spoken"], "All 13 tests passed.")

    def test_stt_homophones_and_trailing_target(self) -> None:
        self.assertEqual(server.normalize_spoken_targets("agents tree"), "agent 3")
        self.assertEqual(server.normalize_spoken_targets("testing agent tree"), "testing agent 3")
        self.assertEqual(server.normalize_spoken_targets("read pane to"), "read pane 2")

        fake_state = {
            "ok": True,
            "panes": [
                {
                    "id": 9,
                    "workspace_index": 1,
                    "pane_index": 2,
                    "agent_num": 3,
                    "agent": True,
                    "state": "idle",
                    "focused": False,
                    "cwd": "/tmp",
                    "job_label": "test",
                }
            ],
            "workspaces": [{"index": 1, "name": "agents", "active": True, "panes": [9]}],
            "counts": {"total": 1, "busy": 0, "finished": 1},
        }
        with patch.object(server, "fetch_panes", return_value=fake_state):
            foc = server.parse_and_execute_command("rdr", None, "agents tree", 2)
            self.assertEqual(foc["action"], "focus")
            self.assertEqual(foc["pane"], 9)

            with patch.object(server, "send_to_pane") as mock_send:
                snd = server.parse_and_execute_command("rdr", None, "testing agent tree", 2)
                self.assertEqual(snd["action"], "send")
                self.assertEqual(snd["pane"], 9)
                mock_send.assert_called_once_with("rdr", None, 9, "testing", True)

                cmp = server.parse_and_execute_command("rdr", None, "compact agent tree", 2)
                self.assertEqual(cmp["spoken"], "Compacted agent 3.")
                mock_send.assert_called_with("rdr", None, 9, "/compact", True)

                clr = server.parse_and_execute_command("rdr", None, "clear", 9)
                self.assertEqual(clr["spoken"], "Cleared agent 3.")
                mock_send.assert_called_with("rdr", None, 9, "/clear", True)

                conv = server.parse_and_execute_command(
                    "rdr",
                    None,
                    "okay let's tell agent 3 to maybe try to look for some features that I'm missing",
                    2,
                )
                self.assertEqual(conv["action"], "send")
                self.assertEqual(conv["pane"], 9)
                mock_send.assert_called_with(
                    "rdr",
                    None,
                    9,
                    "maybe try to look for some features that I'm missing",
                    True,
                )

    def test_sanitize_drops_colons_hyphens_and_filename_dots(self) -> None:
        raw = "Updated server.py (http://10.0.0.100:8765) — check test_server.py; 100% pass!"
        out = server.sanitize_for_speech(raw)
        self.assertNotIn(":", out)
        self.assertNotIn(";", out)
        self.assertNotIn("server.py", out)
        self.assertIn("100% pass!", out)

    def test_directory_navigation_commands(self) -> None:
        home_dir = tempfile.TemporaryDirectory()
        self.addCleanup(home_dir.cleanup)
        home = Path(home_dir.name)
        voice = home / "git" / "rdreh-voice"
        rdreh = home / "git" / "rdreh"
        voice.mkdir(parents=True)
        rdreh.mkdir()
        fake_state = {
            "ok": True,
            "panes": [
                {
                    "id": 9,
                    "workspace_index": 1,
                    "pane_index": 0,
                    "agent_num": 1,
                    "agent": True,
                    "state": "idle",
                    "focused": True,
                    "cwd": "/home/john/git/rdreh-voice",
                    "job_label": "rdreh-voice",
                }
            ],
            "workspaces": [{"index": 1, "name": "agents", "active": True, "panes": [9]}],
            "counts": {"total": 1, "busy": 0, "finished": 1},
        }
        with patch.object(server, "fetch_panes", return_value=fake_state), patch.object(Path, "home", return_value=home):
            with patch.object(server, "run_rdr", return_value="ok") as mock_rdr:
                res = server.parse_and_execute_command("rdr", None, "open rdreh voice quad", 9)
                self.assertEqual(res["action"], "open_dir")
                self.assertEqual(res["spoken"], "Opened rdreh-voice.")
                mock_rdr.assert_called_once_with("rdr", None, ["add", str(voice), "quad"])

            with patch.object(server, "send_to_pane") as mock_send:
                cd_res = server.parse_and_execute_command("rdr", None, "cd rdreh in agent 1", 9)
                self.assertFalse(cd_res["ok"])
                mock_send.assert_not_called()

                shell_state = {**fake_state, "panes": [dict(fake_state["panes"][0], agent=False, agent_num=None, global_num=1)]}
                with patch.object(server, "fetch_panes", return_value=shell_state):
                    cd_res = server.parse_and_execute_command("rdr", None, "cd rdreh", 9)
                self.assertEqual(cd_res["action"], "cd")
                self.assertEqual(cd_res["spoken"], "Changed pane 1 to rdreh.")
                mock_send.assert_called_once_with("rdr", None, 9, f"cd -- {rdreh}", True)

                wake_res = server.parse_and_execute_command("rdr", None, "r d r tell agent 1 to run tests", 9)
                self.assertEqual(wake_res["action"], "send")
                mock_send.assert_called_with("rdr", None, 9, "run tests", True)

                on_res = server.parse_and_execute_command("rdr", None, "on agent 1 tell it to check features", 2)
                self.assertEqual(on_res["pane"], 9)
                mock_send.assert_called_with("rdr", None, 9, "check features", True)

                stt_res = server.parse_and_execute_command("rdr", None, "patient 1 check for new features", 2)
                self.assertEqual(stt_res["pane"], 9)
                mock_send.assert_called_with("rdr", None, 9, "check for new features", True)

                self.assertEqual(server.normalize_spoken_targets("pageantry"), "agent 3")

    def test_analyze_returns_question_and_options(self) -> None:
        sample = "Which database?\n1. SQLite\n2. Postgres\n3. DuckDB\n4. Redis\n"
        res = analyze_for_tts(sample)
        self.assertEqual(res["question"], "Which database?")
        self.assertEqual(len(res["options"]), 4)
        self.assertEqual(res["options"][2], {"num": 3, "label": "DuckDB"})

    def test_leading_target_prefix_routes_commands_and_messages(self) -> None:
        fake_state = {
            "ok": True,
            "panes": [
                {
                    "id": 9,
                    "workspace_index": 1,
                    "pane_index": 0,
                    "agent_num": 1,
                    "agent": True,
                    "state": "idle",
                    "focused": False,
                    "cwd": "/home/john/git/rdreh",
                    "job_label": "rdreh",
                },
                {
                    "id": 10,
                    "workspace_index": 1,
                    "pane_index": 1,
                    "agent_num": 2,
                    "agent": True,
                    "state": "idle",
                    "focused": True,
                    "cwd": "/home/john/git/rdreh",
                    "job_label": "rdreh",
                },
                {
                    "id": 11,
                    "workspace_index": 1,
                    "pane_index": 2,
                    "agent_num": 3,
                    "agent": True,
                    "state": "idle",
                    "focused": False,
                    "cwd": "/home/john/git/rdreh",
                    "job_label": "rdreh",
                },
            ],
            "workspaces": [{"index": 1, "name": "agents", "active": True, "panes": [9, 10, 11]}],
            "counts": {"total": 3, "busy": 0, "finished": 3},
        }
        with patch.object(server, "fetch_panes", return_value=fake_state):
            with patch.object(server, "send_to_pane") as mock_send:
                r1 = server.parse_and_execute_command("rdr", None, "agent 3 compact", 10)
                self.assertEqual(r1["pane"], 11)
                self.assertEqual(r1["spoken"], "Compacted agent 3.")
                mock_send.assert_called_with("rdr", None, 11, "/compact", True)

                r2 = server.parse_and_execute_command("rdr", None, "agent 2 yes", 9)
                self.assertEqual(r2["pane"], 10)
                self.assertEqual(r2["spoken"], "Sent yes to agent 2.")
                mock_send.assert_called_with("rdr", None, 10, "y", True)

                r3 = server.parse_and_execute_command("rdr", None, "3 check tests", 10)
                self.assertEqual(r3["pane"], 11)
                self.assertEqual(r3["spoken"], "Sent to agent 3.")
                mock_send.assert_called_with("rdr", None, 11, "check tests", True)

                r4 = server.parse_and_execute_command("rdr", None, "one clear", 10)
                self.assertEqual(r4["pane"], 9)
                self.assertEqual(r4["spoken"], "Cleared agent 1.")
                mock_send.assert_called_with("rdr", None, 9, "/clear", True)

            with patch.object(server, "tail_pane", return_value=("All tests passed.", None)) as mock_tail:
                r5 = server.parse_and_execute_command("rdr", None, "agent 1 read", 10)
                self.assertEqual(r5["action"], "read")
                self.assertEqual(r5["pane"], 9)
                self.assertIn("Agent 1", r5["spoken"])
                mock_tail.assert_called_with("rdr", None, 9, 40)

    def test_confidence_gate_and_nbest_alternatives(self) -> None:
        fake_state = {
            "ok": True,
            "panes": [
                {
                    "id": 9,
                    "workspace_index": 1,
                    "pane_index": 0,
                    "agent_num": 1,
                    "agent": True,
                    "state": "idle",
                    "focused": True,
                    "cwd": "/home/john/git/rdreh",
                    "job_label": "rdreh",
                },
                {
                    "id": 11,
                    "workspace_index": 1,
                    "pane_index": 2,
                    "agent_num": 3,
                    "agent": True,
                    "state": "idle",
                    "focused": False,
                    "cwd": "/home/john/git/rdreh",
                    "job_label": "rdreh",
                },
            ],
            "workspaces": [{"index": 1, "name": "agents", "active": True, "panes": [9, 11]}],
            "counts": {"total": 2, "busy": 0, "finished": 2},
        }
        with patch.object(server, "fetch_panes", return_value=fake_state):
            with patch.object(server, "send_to_pane") as mock_send:
                low = server.parse_and_execute_command(
                    "rdr", None, "agent 3 check logs", None, confidence=0.48
                )
                self.assertFalse(low["ok"])
                self.assertEqual(low["action"], "confirm")
                self.assertEqual(low["pending_transcript"], "agent 3 check logs")
                self.assertIn("Say yes to send", low["spoken"])
                mock_send.assert_not_called()

                confirmed = server.parse_and_execute_command(
                    "rdr", None, "agent 3 check logs", None, confidence=0.48, confirmed=True
                )
                self.assertTrue(confirmed["ok"])
                self.assertEqual(confirmed["pane"], 11)
                mock_send.assert_called_with("rdr", None, 11, "check logs", True)

                need_tgt = server.parse_and_execute_command(
                    "rdr", None, "check the logs please", None, confidence=0.92
                )
                self.assertFalse(need_tgt["ok"])
                self.assertEqual(need_tgt["action"], "need_target")
                self.assertIn("Say which agent first", need_tgt["spoken"])

                alt = server.parse_and_execute_command(
                    "rdr",
                    None,
                    "Asian free check logs",
                    9,
                    confidence=0.88,
                    alternatives=["Asian free check logs", "agent 3 check logs"],
                )
                self.assertTrue(alt["ok"])
                self.assertEqual(alt["pane"], 11)
                mock_send.assert_called_with("rdr", None, 11, "check logs", True)

    def test_safety_mode_confirms_mutations_not_reads(self) -> None:
        fake_state = {
            "ok": True,
            "panes": [
                {
                    "id": 17,
                    "workspace_index": 1,
                    "pane_index": 1,
                    "agent_num": 2,
                    "agent": True,
                    "state": "idle",
                    "focused": False,
                    "cwd": "/home/john/git/rdreh",
                    "job_label": "rdreh",
                }
            ],
            "workspaces": [{"index": 1, "name": "agents", "active": True, "panes": [17]}],
            "counts": {"total": 1, "busy": 0, "finished": 1},
        }
        with patch.object(server, "fetch_panes", return_value=fake_state):
            with patch.object(server, "send_to_pane") as mock_send:
                # High-confidence send in safety mode asks for confirmation first
                ask = server.parse_and_execute_command(
                    "rdr",
                    None,
                    "agent tool run tests",
                    None,
                    confidence=0.95,
                    safety_mode=True,
                )
                self.assertFalse(ask["ok"])
                self.assertEqual(ask["action"], "confirm")
                self.assertIn("Agent 2: run tests?", ask["spoken"])
                mock_send.assert_not_called()

                # Confirming executes the send
                done = server.parse_and_execute_command(
                    "rdr",
                    None,
                    "agent tool run tests",
                    None,
                    confidence=0.95,
                    safety_mode=True,
                    confirmed=True,
                )
                self.assertTrue(done["ok"])
                self.assertEqual(done["pane"], 17)
                mock_send.assert_called_once_with("rdr", None, 17, "run tests", True)

            with patch.object(server, "tail_pane", return_value=("Tests passed.", None)):
                # Read-only commands execute immediately even in safety mode
                rd = server.parse_and_execute_command(
                    "rdr", None, "agent 2 read", None, confidence=0.95, safety_mode=True
                )
                self.assertTrue(rd["ok"])
                self.assertEqual(rd["action"], "read")

    def test_numbered_summary_not_treated_as_options(self) -> None:
        raw = (
            "### Practical path\n\n"
            "1. Now: Keep it on GitHub and use your LAN OTA updater.\n"
            "2. Optional free store: F-Droid is free for self-hosting users.\n"
            "3. Play Store later: Only worth doing for broad public discovery.\n"
        )
        res = analyze_for_tts(raw)
        self.assertEqual(res["kind"], "finished")
        self.assertEqual(res["options"], [])
        self.assertEqual(res["question"], "")


if __name__ == "__main__":
    unittest.main()
