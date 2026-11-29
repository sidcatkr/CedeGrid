"""003 FR-060: `command_task` takes exactly the task schema's fields, by their Python names."""
import inspect
import json
import unittest
from pathlib import Path

from cedegrid.client import command_task
from cedegrid.errors import ValidationError

FIXTURE = Path(__file__).resolve().parents[2] / "tests" / "contracts" / "task-schema.json"


class TaskSchemaTests(unittest.TestCase):
    def test_command_task_takes_every_schema_field(self):
        fields = [field["name"] for field in json.loads(FIXTURE.read_text())["fields"]]
        parameters = list(inspect.signature(command_task).parameters)
        self.assertEqual(sorted(parameters), sorted(fields))

    def test_threads_takes_auto_or_nothing(self):
        self.assertEqual(command_task("t", ["true"], "/tmp", threads="auto")["threads"], "auto")
        self.assertNotIn("threads", command_task("t", ["true"], "/tmp"))
        with self.assertRaises(ValidationError):
            command_task("t", ["true"], "/tmp", threads="4")


if __name__ == "__main__":
    unittest.main()
