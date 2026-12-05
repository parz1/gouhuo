"""Guard against reconnect resets and exit races producing misleading totals."""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from importlib.util import module_from_spec, spec_from_file_location

spec = spec_from_file_location("summary", Path(__file__).with_name("summarize-bot-stress.py"))
summary = module_from_spec(spec)
spec.loader.exec_module(summary)

spec = spec_from_file_location("stress", Path(__file__).with_name("bot-stress.py"))
stress = module_from_spec(spec)
spec.loader.exec_module(stress)


class SummaryTests(unittest.TestCase):
    def test_early_light_failure_keeps_summary_and_fails_batch_after_remaining_cases(self):
        def spawn(executable, arguments, environment, directory, name):
            if name == "server":
                (directory / "server.stdout.log").write_text("gouhuo://j/abc")
                code = "import time; time.sleep(30)"
            elif directory.name == "1-clean":
                (directory / "bots.jsonl").write_text('{"event":"error","error":"login failed"}\n')
                code = "raise SystemExit(7)"
            else:
                code = "raise SystemExit(0)"
            return subprocess.Popen([sys.executable, "-c", code])

        args = ["stress", "--light", "--counts", "1,2", "--seconds", "2", "--sample-ms", "100",
                "--server", sys.executable, "--bot", sys.executable]
        with tempfile.TemporaryDirectory() as tmp, patch.object(stress, "ROOT", Path(tmp)), \
                patch.object(stress, "spawn", spawn), patch.object(sys, "argv", args):
            self.assertEqual(stress.main(), 1)
            results = json.loads(next(Path(tmp).rglob("summary.json")).read_text())
            self.assertEqual([(r["mode"], r["exit_code"]) for r in results], [("light", 7), ("light", 0)])
            self.assertEqual(results[0]["connected"], 0)
            self.assertEqual(results[0]["errors"][0]["error"], "login failed")

    def test_resets_are_accumulated_and_exit_race_memory_is_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            case = Path(tmp) / "1-clean"
            case.mkdir()
            rows = [{"bot": 1, "event": "connected"}]
            for generation, elapsed, underruns, amount, event in [
                (1, 0, 0, 0, "sample"), (1, 5000, 2, 100, "sample"),
                (1, 6000, 5, 300, "sample"), (2, 7000, 1, 10, "sample"),
                (2, 8000, 3, 110, "finished")
            ]:
                net = dict(overflow=0, send_errors=0, accepted_bytes=amount, delivered_bytes=amount)
                rows.append(dict(bot=1, event=event, generation=generation, elapsed_ms=elapsed,
                                 underruns=underruns, up=net, down=net, udp_ok=True,
                                 audible_frames=20, audio_opens=generation))
            rows.extend([dict(bot=1, event="recovery", action="Lost", elapsed_ms=6200),
                         dict(bot=1, event="recovery", action="Recovered", elapsed_ms=7200)])
            resource = dict(elapsed_s=10, interval_s=1, server_cpu_core_pct=25, bots_cpu_core_pct=50,
                            server_private_bytes=1048576, server_working_set_bytes=1048576,
                            bots_private_bytes=2097152, bots_working_set_bytes=2097152, bot_threads=10)
            raced = dict(resource, elapsed_s=31, bots_private_bytes=None, bots_working_set_bytes=None)
            for name, values in [("bots.jsonl", rows), ("resources.jsonl", [resource, raced])]:
                (case / name).write_text("\n".join(json.dumps(r) for r in values), encoding="utf-8")
            (case / "status.json").write_text('{"bot_exit_code":0}', encoding="utf-8")
            result = summary.summarize(case)
            self.assertEqual(result["underruns"], 8)
            self.assertEqual(result["udp_ingress_mbps"], 0.001)
            self.assertEqual(result["audio_opens_max"], 2)
            self.assertEqual(result["server_cpu_core_pct"], 25)
            self.assertEqual(result["bots_private_peak_mib"], 2)
            self.assertEqual(result["recovery_ms_max"], 1000)
            self.assertEqual(result["final_healthy"], 1)

    def test_light_cases_use_the_window_the_bots_report(self):
        with tempfile.TemporaryDirectory() as tmp:
            case = Path(tmp) / "2-clean"
            case.mkdir()
            rows = [dict(bot=1, event="connected", light=True), dict(bot=2, event="connected", light=True),
                    dict(event="load_ready", elapsed_ms=4000),
                    dict(bot=1, event="load_bot", alive=True), dict(bot=2, event="load_bot", alive=False),
                    dict(event="load_summary", window_s=3.0, forwarded_streams=2, delivery_loss_pct=0.5)]
            # Unix samples: no private bytes, a busiest thread but no named one.
            # Login work before the window and the teardown after it are excluded,
            # as is the sample that straddles the start of the window.
            resources = [dict(elapsed_s=end, interval_s=1, server_cpu_core_pct=cpu, bots_cpu_core_pct=cpu / 2,
                              server_top_thread_cpu_core_pct=top, server_voice_thread_cpu_core_pct=None,
                              server_private_bytes=None, server_working_set_bytes=3 * 2**20, server_threads=7,
                              bots_private_bytes=None, bots_working_set_bytes=2**20, bot_threads=9)
                         for end, cpu, top in [(3, 300, 10), (4.5, 200, 20), (5.5, 60, 50), (6.5, 80, 70), (8, 400, 5)]]
            resources.append(dict(resources[0], elapsed_s=9, server_cpu_core_pct=None, bots_cpu_core_pct=None,
                                  server_top_thread_cpu_core_pct=None, bot_threads=None, server_threads=None))
            for name, values in [("bots.jsonl", rows), ("resources.jsonl", resources)]:
                (case / name).write_text("\n".join(json.dumps(r) for r in values), encoding="utf-8")
            (case / "status.json").write_text('{"bot_exit_code":0}', encoding="utf-8")
            result = summary.summarize(case)
            self.assertEqual(result["mode"], "light")
            self.assertEqual((result["connected"], result["finished"]), (2, 1))
            self.assertEqual(result["cpu_samples"], 2)
            self.assertEqual(result["server_cpu_core_pct"], 70)
            self.assertEqual(result["server_top_thread_cpu_core_pct"], 60)
            self.assertEqual(result["server_top_thread_cpu_core_max_pct"], 70)
            self.assertIsNone(result["server_voice_thread_cpu_core_pct"])
            self.assertEqual(result["bots_cpu_core_pct"], 35)
            self.assertEqual(result["server_working_set_peak_mib"], 3)
            self.assertEqual(result["server_private_peak_mib"], 0)
            self.assertEqual((result["server_threads_peak"], result["bot_threads_peak"]), (7, 9))
            self.assertEqual((result["forwarded_streams"], result["delivery_loss_pct"]), (2, 0.5))
            self.assertEqual(summary.report(Path(tmp))[0]["count"], 2)


if __name__ == "__main__":
    unittest.main()
