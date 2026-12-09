# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: MIT

"""Exercise the mock's handlers directly, without another server or fixed port."""

import io
import json
import tempfile
import unittest
from email.message import Message
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

from redfishMockupServer import RfMockupServer


class MockContractTests(unittest.TestCase):
    def setUp(self):
        """Use real recorded files and isolated handler state for each test."""
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.resource = Path(temp.name) / "redfish/v1/Systems/1"
        self.resource.mkdir(parents=True)
        self.handler = object.__new__(RfMockupServer)
        self.handler.server = SimpleNamespace(mockDir=temp.name, shortForm=False, headers=True)
        self.handler.patchedLinks = {}
        self.handler.afterGetUpdates = {}
        self.handler.beforePatchUpdates = {}
        self.handler.patchRequests = {}
        self.handler.getRequests = []
        self.handler.try_to_sleep = Mock()
        self.handler.send_response = Mock()
        self.handler.send_header = Mock()
        self.handler.end_headers = Mock()
        self.handler.wfile = io.BytesIO()
        self.handler.headers = Message()
        self.handler.path = "/redfish/v1/Systems/1"

    def test_recorded_revisions(self):
        """GET must preserve recorded ambiguity; PATCH must not choose its first tag."""
        recorded = {"ETag": '"one"', "etag": '"two"'}
        for headers, override, expected, condition, status in [
            # Null GET metadata leaves the body revision usable by the client.
            (None, {}, [], '"body"', 204),
            # One recorded header is the authority over the body annotation.
            ({"ETag": '"one"'}, {}, ['"one"'], '"one"', 204),
            # Repeated fields remain visible and cannot authorize a first-tag write.
            (recorded, {}, ['"one"', '"two"'], '"one"', 412),
            # Explicit suppression and replacement override the recording as before.
            (recorded, {"@mock.etagHeader": None}, [], '"body"', 204),
            (recorded, {"@mock.etagHeader": '"override"'}, ['"override"'], '"override"', 204),
        ]:
            with self.subTest(headers=headers, override=override):
                self.handler.patchedLinks.clear()
                self.handler.send_header.reset_mock()
                self.handler.wfile = io.BytesIO()
                payload = {"@odata.etag": '"body"', "Name": "before", **override}
                (self.resource / "index.json").write_text(json.dumps(payload))
                (self.resource / "headers.json").write_text(json.dumps({"GET": headers}))
                self.handler.do_GET()
                self.handler.send_response.assert_called_with(200)
                emitted = [args[1] for args, _ in self.handler.send_header.call_args_list
                           if args[0].lower() == "etag"]
                self.assertEqual(emitted, expected)
                self.assertEqual(json.loads(self.handler.wfile.getvalue())["@odata.etag"], '"body"')

                body = b'{"Name":"after"}'
                self.handler.headers = Message()
                self.handler.headers["Content-Length"] = str(len(body))
                self.handler.headers["If-Match"] = condition
                self.handler.rfile = io.BytesIO(body)
                self.handler.do_PATCH()
                self.handler.send_response.assert_called_with(status)
                _, stored = self.handler.get_cached_link(str(self.resource / "index.json"))
                self.assertEqual(stored["Name"], "after" if status == 204 else "before")

    def test_journal_path(self):
        """A trailing slash must not hide an actual PATCH from the request journal."""
        (self.resource / "index.json").write_text('{"Name":"before"}')
        body = b'{"Name":"after"}'
        self.handler.headers["Content-Length"] = str(len(body))
        self.handler.headers["If-Match"] = "*"
        self.handler.rfile = io.BytesIO(body)
        self.handler.do_PATCH()
        self.handler.send_response.assert_called_with(204)
        for suffix in ("?mockPatchRequests=true", "/?mockPatchRequests=true"):
            with self.subTest(suffix=suffix):
                self.handler.path = "/redfish/v1/Systems/1" + suffix
                self.handler.wfile = io.BytesIO()
                self.handler.do_GET()
                self.assertEqual(json.loads(self.handler.wfile.getvalue()), [["*"]])

    def test_get_journal_does_not_consume_staged_changes(self):
        """Reading the observer must neither record itself nor advance firmware state."""
        (self.resource / "index.json").write_text('{"Name":"before"}')
        path = str(self.resource / "index.json")
        self.handler.afterGetUpdates[path] = {"Name": "after"}
        # Observe before and after the actual GET, with both URL spellings.
        for suffix in ("?mockGetRequests=true", "/?mockGetRequests=true"):
            self.handler.path = "/redfish/v1/Systems/1" + suffix
            self.handler.wfile = io.BytesIO()
            self.handler.do_GET()
            self.assertEqual(json.loads(self.handler.wfile.getvalue()), [])
            self.assertIn(path, self.handler.afterGetUpdates)
        self.handler.path = "/redfish/v1/Systems/1/"
        self.handler.wfile = io.BytesIO()
        self.handler.do_GET()
        self.assertEqual(json.loads(self.handler.wfile.getvalue())["Name"], "before")
        self.handler.path = "/redfish/v1/Systems/1?mockGetRequests=true"
        self.handler.wfile = io.BytesIO()
        self.handler.do_GET()
        self.assertEqual(json.loads(self.handler.wfile.getvalue()), ["Systems/1"])
        self.assertEqual(self.handler.patchedLinks[path]["Name"], "after")


if __name__ == "__main__":
    unittest.main()
