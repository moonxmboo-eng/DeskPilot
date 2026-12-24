import json
import unittest
import httpx
import vision

PNG = b'\x89PNG\r\n\x1a\n'

def response(action): return httpx.Response(200, json={"choices":[{"message":{"content":json.dumps(action)}}]})

class VisionTests(unittest.TestCase):
    def setUp(self):
        self.env = {"DESKPILOT_BASE_URL": "http://127.0.0.1:8080/v1", "DESKPILOT_MODEL": "test-model"}
        self.old = {k: __import__('os').environ.get(k) for k in self.env}
        __import__('os').environ.update(self.env)
    def tearDown(self):
        for k,v in self.old.items():
            if v is None: __import__('os').environ.pop(k, None)
            else: __import__('os').environ[k] = v
        vision._transport = None
    def test_click(self):
        sent=[]
        def accept(req):
            sent.append(json.loads(req.content))
            return response({"kind":"click","x":1,"y":2})
        vision._transport = httpx.MockTransport(accept)
        self.assertEqual(vision.propose(PNG,"goal"),{"kind":"click","x":1,"y":2})
        self.assertEqual(len(sent[0]["messages"]),1)
        parts=sent[0]["messages"][0]["content"]
        self.assertEqual(sum(p["type"]=="image_url" for p in parts),1)
        self.assertIn("1000",next(p["text"] for p in parts if p["type"]=="text"))
    def test_reject_bad_coords_and_extra_fields(self):
        for bad in [dict(x=0.5,y=50),dict(x=-2,y=4),dict(x=1001,y=0),dict(x=55,y=70,cmd="go")]:
            vision._transport=httpx.MockTransport(lambda req: response(dict(kind="click",**bad)))
            with self.subTest(bad=bad),self.assertRaises(ValueError): vision.propose(PNG,"goal")
    def test_bad_action(self):
        vision._transport = httpx.MockTransport(lambda req: response({"kind":"click","x":"bad","y":0}))
        with self.assertRaises(ValueError): vision.propose(PNG, "goal")
    def test_redirect(self):
        vision._transport = httpx.MockTransport(lambda req: httpx.Response(307, headers={"location":"https://evil.example"}))
        with self.assertRaises(ValueError): vision.propose(PNG, "goal")

if __name__ == "__main__": unittest.main()