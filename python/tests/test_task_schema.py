"""003 FR-060: `command_task` takes exactly the task schema's fields, by their Python names."""
import inspect
import json
import os
import unittest
from pathlib import Path

from cedegrid.client import command_task
from cedegrid.errors import ValidationError

def repository_file(test, relative):
    """A file from the repository checkout. Run from an installed package, the tests find it
    through CEDEGRID_REPOSITORY, and skip without it."""
    root = Path(os.environ.get("CEDEGRID_REPOSITORY") or Path(__file__).resolve().parents[2])
    path = root / relative
    if not path.is_file():
        test.skipTest(f"needs {relative} from the repository; set CEDEGRID_REPOSITORY")
    return path


class TaskSchemaTests(unittest.TestCase):
    def test_command_task_takes_every_schema_field(self):
        fixture = repository_file(self, "tests/contracts/task-schema.json")
        fields = [field["name"] for field in json.loads(fixture.read_text())["fields"]]
        parameters = list(inspect.signature(command_task).parameters)
        self.assertEqual(sorted(parameters), sorted(fields))

    def test_threads_takes_auto_or_nothing(self):
        self.assertEqual(command_task("t", ["true"], "/tmp", threads="auto")["threads"], "auto")
        self.assertNotIn("threads", command_task("t", ["true"], "/tmp"))
        with self.assertRaises(ValidationError):
            command_task("t", ["true"], "/tmp", threads="4")


if __name__ == "__main__":
    unittest.main()
