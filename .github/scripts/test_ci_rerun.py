import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("ci_rerun", Path(__file__).with_name("ci-rerun.py"))
ci_rerun = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci_rerun)

SHA = "a" * 40


def job(name, conclusion, runner_id=7):
    return {"name": name, "conclusion": conclusion, "runner_id": runner_id}


def stranded(name):
    # What GitHub reports for a job no hosted runner acquired.
    return job(name, "cancelled", runner_id=0)


class CiRerunTests(unittest.TestCase):
    def test_reruns_jobs_no_runner_picked_up(self):
        jobs = [job("lint", "success"), stranded("checks / test (macos-latest)"), job("publish", "skipped")]
        rerun, reason = ci_rerun.decide(jobs, 1, SHA, SHA)
        self.assertTrue(rerun, reason)
        self.assertIn("checks / test (macos-latest)", reason)

    def test_a_later_attempt_and_a_tag_rerun_too(self):
        self.assertTrue(ci_rerun.decide([stranded("test")], 3, SHA, None)[0])

    def test_a_job_that_ran_and_failed_is_left_for_a_person(self):
        jobs = [stranded("checks / test (macos-latest)"), job("checks / native (ubuntu-latest)", "failure")]
        rerun, reason = ci_rerun.decide(jobs, 1, SHA, SHA)
        self.assertFalse(rerun)
        self.assertIn("checks / native (ubuntu-latest)", reason)

    def test_a_job_cancelled_while_running_is_not_stranded(self):
        # A timeout or a manual cancel ends a job that had a runner.
        self.assertFalse(ci_rerun.decide([job("native", "cancelled")], 1, SHA, SHA)[0])

    def test_a_moved_branch_is_not_rerun(self):
        rerun, reason = ci_rerun.decide([stranded("test")], 1, SHA, "b" * 40)
        self.assertFalse(rerun)
        self.assertIn("moved on", reason)

    def test_attempts_stop_at_the_cap(self):
        self.assertFalse(ci_rerun.decide([stranded("test")], ci_rerun.MAX_ATTEMPTS, SHA, SHA)[0])
        self.assertTrue(ci_rerun.decide([stranded("test")], ci_rerun.MAX_ATTEMPTS - 1, SHA, SHA)[0])

    def test_nothing_failed_is_no_rerun(self):
        self.assertFalse(ci_rerun.decide([job("lint", "success")], 1, SHA, SHA)[0])


if __name__ == "__main__":
    unittest.main()
