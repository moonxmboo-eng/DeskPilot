"""Behavior tests: no screen capture or hardware input."""
import unittest
from PIL import Image
from control import Controller, validate, pixel, Refused
from native import Input, dispatch, absolute, packet, key_event, mouse_event
import ctypes as ct

class Surface:
    def __init__(self):
        self.picture = Image.new("RGB", (401, 201), "white")
        self.identity = (1, 2, (0, 0, 401, 201))
        self.sent = []
        self.armed = True
    def capture(self):
        if not self.armed: raise Refused("paused")
        return self.identity, self.picture.copy()
    def apply(self, identity, action):
        self.sent.append(action)
    def stop(self): self.armed = False

class Controls(unittest.TestCase):
    def setUp(self):
        self.surface = Surface()
        self.time = 1.0
        self.c = Controller(self.surface, clock=lambda: self.time)
        self.frame, self.png = self.c.observe()
        self.ticket = self.frame["frame_id"]
        self.click = {"kind":"click", "x":500,"y":1000}
    def test_scale_and_once(self):
        self.assertEqual(self.png[:4], bytes([137,80,78,71]))
        self.c.act(self.ticket, self.click)
        self.assertEqual(self.surface.sent, [{"kind":"click","x":200,"y":200}])
        with self.assertRaises(Refused): self.c.act(self.ticket,self.click)
        self.assertEqual(pixel(1000,1920),1919)
    def test_stale_after_observe(self):
        self.c.observe()
        with self.assertRaises(Refused): self.c.act(self.ticket,self.click)
        self.assertFalse(self.surface.sent)
    def test_deadline(self):
        self.time += 31
        with self.assertRaises(Refused): self.c.act(self.ticket,self.click)
        self.assertFalse(self.surface.sent)
    def test_changed_pixels(self):
        self.surface.picture.putpixel((200,200),(0,0,0))
        with self.assertRaises(Refused): self.c.act(self.ticket,self.click)
        self.assertFalse(self.surface.sent)
    def test_unrelated_small_animation_allowed(self):
        self.surface.picture.putpixel((5,5),(0,0,0))
        self.c.act(self.ticket,self.click)
        self.assertEqual(self.surface.sent,[{"kind":"click","x":200,"y":200}])
    def test_changed_window(self):
        self.surface.identity=(2,3,(0,0,401,201))
        with self.assertRaises(Refused): self.c.act(self.ticket,{"kind":"key","keys":"enter"})
        self.assertFalse(self.surface.sent)
    def test_stop(self):
        self.c.stop()
        with self.assertRaises(Refused): self.c.act(self.ticket,self.click)
        self.assertFalse(self.surface.armed)
    def test_bad_input(self):
        for a in [dict(self.click,x=-1),dict(self.click,y=1001),dict(self.click,y=True),
                  dict(self.click,cmd="bad"),{"kind":"shell"},{"kind":"type","text":""},
                  {"kind":"key","keys":"ctrl+not-a-key"},{"kind":"type","text":"a\nb"},
                  {"kind":"drag","x":10,"y":40},{"kind":"scroll","x":1,"y":1,"delta":0}]:
            with self.subTest(a=a),self.assertRaises(ValueError): validate(a)
    def test_stop_during_suggestion(self):
        def model(png,goal):
            self.c.stop()
            return self.click
        with self.assertRaises(Refused): self.c.suggest(self.ticket,"go",model)
        self.assertFalse(self.surface.sent)
    def test_single_frame_suggestion(self):
        answer=self.c.suggest(self.ticket,"go",lambda png,goal: self.click)
        self.assertEqual(answer["action"],self.click)
        self.assertFalse(self.surface.sent)

class DirectInput(unittest.TestCase):
    def setUp(self):
        self.events=[]
        self.bounds=(-1920,0,3840,1080)
    def drive(self,a,guard=lambda x,y:None):
        dispatch(a,(-1920,0),self.bounds,self.events.extend,guard)
    def test_win32_layout(self):
        self.assertEqual(ct.sizeof(Input),40 if ct.sizeof(ct.c_void_p)==8 else 28)
        self.assertEqual(packet(mouse_event(2)).mi.dwFlags,2)
        self.assertEqual(packet(key_event(13)).ki.wVk,13)
    def test_negative_monitor_click(self):
        self.assertEqual(absolute(-1920,0,self.bounds),(0,0))
        self.assertEqual(absolute(1919,1079,self.bounds),(65535,65535))
        self.drive({"kind":"click","x":0,"y":0})
        self.assertEqual([p.mi.dwFlags for p in self.events],[0xC001,2,4])
    def test_unicode_surrogate_pairs(self):
        self.drive({"kind":"type","text":"简🌲"})
        self.assertEqual([p.ki.wScan for p in self.events[::2]],[0x7b80,0xd83c,0xdf32])
        self.assertEqual([p.ki.dwFlags for p in self.events],[4,6]*3)
    def test_chord_release(self):
        self.drive({"kind":"key","keys":"ctrl+s"})
        self.assertEqual([(p.ki.wVk,p.ki.dwFlags) for p in self.events],[(17,0),(83,0),(83,2),(17,2)])
    def test_drag_aborts_releasing_button(self):
        def guard(x,y):
            if len(self.events) >= 2: raise Refused("takeover")
        with self.assertRaises(Refused): self.drive({"kind":"drag","x":5,"y":5,"x2":10,"y2":20},guard)
        self.assertEqual(self.events[-1].mi.dwFlags,4)
    def test_wheel_and_right_click(self):
        self.drive({"kind":"scroll","x":5,"y":5,"delta":-2})
        self.assertEqual(self.events[-1].mi.mouseData,2**32-240)
        self.drive({"kind":"right_click","x":0,"y":0})
        self.assertEqual([p.mi.dwFlags for p in self.events[-2:]],[8,16])
