import bpy, math, random
from mathutils import Vector
random.seed(8)
bpy.ops.object.select_all(action='SELECT'); bpy.ops.object.delete(use_global=False)
def mat(n,c,rough=.8):
 m=bpy.data.materials.new(n); m.diffuse_color=(*c,1); m.use_nodes=True; p=m.node_tree.nodes.get('Principled BSDF'); p.inputs['Base Color'].default_value=(*c,1); p.inputs['Roughness'].default_value=rough; return m
stone=mat('鏆栫伆鐭崇伆宀?,(0.48,.46,.42)); trim=mat('娴呰壊鐭虫潗',(.68,.64,.56)); roof=mat('闈掔伆鐭虫澘灞嬮《',(.105,.16,.21)); dark=mat('娣辫壊绐楁礊',(.045,.065,.075)); wood=mat('姗℃湪澶ч棬',(.24,.12,.06)); gold=mat('鏃楀笢閲戣壊',(.75,.48,.12)); red=mat('鍕冭壆绗孩鏃?,(.42,.035,.035)); grass=mat('鑽夊湴',(.20,.28,.18)); pathmat=mat('鐭虫澘璺?,(.40,.37,.31))
def cube(n,loc,scale,m,bevel=0):
 bpy.ops.mesh.primitive_cube_add(size=1,location=loc); o=bpy.context.object; o.name=n; o.dimensions=scale; bpy.ops.object.transform_apply(location=False,rotation=False,scale=True); o.data.materials.append(m)
 if bevel: mod=o.modifiers.new('杈圭紭纾ㄦ崯','BEVEL'); mod.width=bevel; mod.segments=2; o.modifiers.new('娉曠嚎','WEIGHTED_NORMAL')
 return o
def cyl(n,loc,r,depth,m,verts=32):
 bpy.ops.mesh.primitive_cylinder_add(vertices=verts,radius=r,depth=depth,location=loc); o=bpy.context.object; o.name=n; o.data.materials.append(m); o.modifiers.new('娉曠嚎','WEIGHTED_NORMAL'); return o
def cone(n,loc,r,depth,m):
 bpy.ops.mesh.primitive_cone_add(vertices=32,radius1=r,radius2=0,depth=depth,location=loc); o=bpy.context.object; o.name=n; o.data.materials.append(m); return o
def battlements(x,y,z,r,count=14):
 for i in range(count):
  a=2*math.pi*i/count; o=cube('濉旀ゼ鍨涘彛',(x+r*math.cos(a),y+r*math.sin(a),z),(.52,.42,.58),trim,.025); o.rotation_euler.z=a
# grounds
cube('鑽夊湴鍩哄骇',(0,0,-.45),(27,25,.8),grass,.3)
cube('搴櫌鍦伴潰',(0,0,.02),(16,15,.18),pathmat,.05)
# outer walls, gate opening front at y=-7
for x in [-5.1,5.1]: cube('鍓嶅煄澧?,(x,-7,2.1),(5.8,.85,4.2),stone,.07)
for x in [-8,8]: cube('渚у煄澧?,(x,0,2.1),(.85,14,4.2),stone,.07)
cube('鍚庡煄澧?,(0,7,2.1),(16,.85,4.2),stone,.07)
for y in [-7,7]:
 for i in range(-12,13):
  x=i*.64
  if y==-7 and abs(x)<2.25: continue
  cube('鍩庡鍨涘彛',(x,y,4.48),(.37,1,.62),trim,.025)
for x in [-8,8]:
 for i in range(-10,11): cube('渚у鍨涘彛',(x,i*.65,4.48),(1,.38,.62),trim,.025)
# corner towers with roof and battlements
for x in [-8,8]:
 for y in [-7,7]:
  cyl('鍦嗗舰瑙掓ゼ',(x,y,3.05),1.55,6.1,stone)
  cyl('瑙掓ゼ妾愬彛',(x,y,6.05),1.75,.25,trim)
  battlements(x,y,6.48,1.52)
  cone('鐭虫澘灏栧',(x,y,8.0),1.38,2.65,roof)
  cyl('濉斿皷',(x,y,9.55),.07,.5,gold,12)
  if y==-7:
   for z in [2.5,4.6]: cube('濉旀ゼ绠獥',(x,y-1.548,z),(.20,.06,.8),dark,.02)
# central keep
cube('涓ぎ涓诲牎',(0,1.5,4.1),(7.4,6.2,8.2),stone,.1)
for x in [-3.45,3.45]:
 for y in [-1.3,4.3]:
  cyl('涓诲牎瑙掑',(x,y,5.0),.9,10,trim,24); cone('涓诲牎瑙掑灞嬮《',(x,y,11),1.06,2.2,roof)
# roof ridge as mesh
verts=[(-4,-1.8,8.2),(4,-1.8,8.2),(4,4.8,8.2),(-4,4.8,8.2),(-4,1.5,10.7),(4,1.5,10.7)]
faces=[(0,1,5,4),(3,4,5,2),(0,4,3),(1,2,5)]
mesh=bpy.data.meshes.new('涓诲牎灞嬮《缃戞牸'); mesh.from_pydata(verts,[],faces); mesh.update(); o=bpy.data.objects.new('涓诲牎鍙屽潯灞嬮《',mesh); bpy.context.collection.objects.link(o); o.data.materials.append(roof)
# keep front windows
for x in [-2.25,0,2.25]:
 for z in [3.0,5.4,7.0]:
  cube('涓诲牎绐楁',(x,-1.615,z),(.69,.12,1.30),trim,.05); cube('涓诲牎绐楁礊',(x,-1.69,z),(.44,.06,1.02),dark,.06); cube('绐楁',(x,-1.73,z),(.045,.04,1),trim)
# gatehouse flanking entrance, lintel, timber gate
for x in [-2,2]:
 cube('闂ㄦゼ澧?,(x,-7,3.0),(1.5,2,6),trim,.08)
 for i in [-1,0,1]: cube('闂ㄦゼ鍨涘彛',(x+i*.48,-7,6.25),(.32,2.1,.55),trim,.02)
cube('澶ч棬涓婃柟妯',(0,-7,4.25),(3.0,1.8,1.4),trim,.08)
cube('姗℃湪鍙屾墖闂?,(0,-7.94,1.75),(2.55,.16,3.5),wood,.08)
for x in [-1.05,-.7,-.35,0,.35,.7,1.05]: cube('闂ㄦ澘鎺ョ紳',(x,-8.04,1.75),(.035,.035,3.4),dark)
for z in [.75,2.5]: cube('闂ㄤ笂閾佺畭',(0,-8.06,z),(2.48,.04,.09),dark)
# approach stones
for j in range(6):
 for i in range(3): cube('鍏ュ彛鐭虫澘',((i-1)*1.1,-8.7-j*.9,.05),(1,.8,.12),pathmat,.03)
# flag
cyl('鏃楁潌',(0,1.5,11.9),.045,2.5,gold,12)
cube('鍩庡牎鏃楀笢',(.65,1.5,12.6),(1.3,.06,.65),red,.02)
# scene
world=bpy.context.scene.world; world.color=(.35,.35,.35)
bpy.ops.object.light_add(type='SUN',location=(0,-5,15)); bpy.context.object.rotation_euler=(math.radians(25),math.radians(-30),math.radians(-25)); bpy.context.object.data.energy=2.3
bpy.ops.object.camera_add(location=(27,-36,27)); cam=bpy.context.object; cam.rotation_euler=(Vector((0,0,4))-cam.location).to_track_quat('-Z','Y').to_euler(); cam.data.type='ORTHO'; cam.data.ortho_scale=34; bpy.context.scene.camera=cam
# set interactive viewport to a composed angle
for screen in bpy.data.screens:
 for area in screen.areas:
  if area.type=='VIEW_3D':
   sp=area.spaces.active; sp.region_3d.view_rotation=cam.rotation_euler.to_quaternion(); sp.region_3d.view_distance=31; sp.region_3d.view_location=(0,0,4); sp.shading.type='MATERIAL'
bpy.context.scene.render.engine='BLENDER_EEVEE'
bpy.context.scene.render.resolution_x=1200; bpy.context.scene.render.resolution_y=900
bpy.ops.wm.save_as_mainfile(filepath=r'castle_model/European_Castle.blend')
print('CASTLE_SAVED',len(bpy.data.objects))

