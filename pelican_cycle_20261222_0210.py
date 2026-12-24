import bpy, math, os
from mathutils import Vector

bpy.ops.object.select_all(action='SELECT')
bpy.ops.object.delete(use_global=False)
for m in bpy.data.materials:
    bpy.data.materials.remove(m)

def material(name, color, roughness=.46, metallic=0):
    m=bpy.data.materials.new(name); m.diffuse_color=(*color,1); m.use_nodes=True
    p=m.node_tree.nodes.get('Principled BSDF'); p.inputs['Base Color'].default_value=(*color,1)
    p.inputs['Roughness'].default_value=roughness; p.inputs['Metallic'].default_value=metallic
    return m
cream=material('Feathers - warm ivory',(.91,.88,.77))
white=material('Feathers - white',(1,.98,.90))
wing=material('Wing shadow',(.70,.75,.72))
orange=material('Beak - golden orange',(1,.39,.055))
pouch=material('Throat pouch',(1,.57,.13))
dark=material('Tire rubber',(.025,.043,.054),.7)
metal=material('Warm metal',(.77,.81,.78),.25,.7)
red=material('Bicycle frame - coral',(.87,.14,.095),.3,.15)
black=material('Eye and handle grips',(.018,.028,.038),.3)
ground=material('Sand',(.86,.77,.59),.8)
sky=material('Backdrop',(.34,.70,.74),.8)
accent=material('Basket',(.63,.34,.13),.7)

def assign(obj, mat):
    obj.data.materials.append(mat)
    return obj
def smooth(obj):
    if obj.type=='MESH':
        for p in obj.data.polygons: p.use_smooth=True
    return obj
def sphere(name, loc, scale, mat):
    bpy.ops.mesh.primitive_uv_sphere_add(segments=32, ring_count=16, location=loc)
    o=bpy.context.object; o.name=name; o.scale=scale; assign(o,mat); smooth(o); return o
def rod(name, a, b, radius, mat, verts=16):
    a,b=Vector(a),Vector(b); d=b-a
    bpy.ops.mesh.primitive_cylinder_add(vertices=verts, radius=radius, depth=d.length, location=(a+b)/2)
    o=bpy.context.object; o.name=name; o.rotation_euler=d.to_track_quat('Z','Y').to_euler(); assign(o,mat); smooth(o); return o
def torus(name, loc, major, minor, mat, parent=None):
    bpy.ops.mesh.primitive_torus_add(major_segments=64,minor_segments=12,location=loc,major_radius=major,minor_radius=minor,rotation=(math.pi/2,0,0))
    o=bpy.context.object; o.name=name; assign(o,mat); smooth(o)
    if parent:
        o.parent=parent; o.matrix_parent_inverse=parent.matrix_world.inverted()
    return o
def attach(obj,parent):
    obj.parent=parent; obj.matrix_parent_inverse=parent.matrix_world.inverted()
def empty(name, loc):
    o=bpy.data.objects.new(name,None); bpy.context.collection.objects.link(o); o.location=loc; return o
def text_obj(body, loc, size, mat):
    c=bpy.data.curves.new('Typography','FONT'); c.body=body; c.align_x='CENTER'; c.size=size; c.extrude=.002
    o=bpy.data.objects.new(body,c); bpy.context.collection.objects.link(o); o.location=loc; o.rotation_euler=(math.pi/2,0,0); assign(o,mat); return o

# Grounded, toy-like bicycle; the wheel spin, crank and legs form a seamless four-second loop.
wheel_z=.83; rear=(-1.45,0,wheel_z); front=(1.45,0,wheel_z)
for name,center in [('Rear wheel',rear),('Front wheel',front)]:
    root=empty(name+' rotating hub',center)
    torus(name+' tire',center,.72,.105,dark,root)
    torus(name+' rim',(center[0],-.006,center[2]),.70,.027,metal,root)
    hub=rod(name+' axle',(center[0],-.16,center[2]),(center[0],.16,center[2]),.075,metal); attach(hub,root)
    for i in range(12):
        a=i*math.tau/12
        spoke=rod(name+' spoke', (center[0],-.04,center[2]),(center[0]+.69*math.cos(a),-.04,center[2]+.69*math.sin(a)),.012,metal,8); attach(spoke,root)
    root.rotation_euler[1]=0; root.keyframe_insert(data_path='rotation_euler',frame=1,index=1)
    root.rotation_euler[1]=-math.tau; root.keyframe_insert(data_path='rotation_euler',frame=97,index=1)

crank=(-.10,0,1.02); seat=(-.63,0,1.83); steering=(.82,0,1.85)
for name,a,b in [ ('top tube',seat,steering),('down tube',steering,crank),('seat tube',crank,seat),('chain stay',rear,crank),('seat stay',rear,seat),('fork',front,steering) ]:
    rod('Coral '+name,a,b,.055,red)
rod('Head tube',(.79,0,1.72),(.91,0,2.00),.075,metal)
rod('Handle stem',(.91,0,2),(.93,0,2.18),.04,metal)
rod('Handlebar',(.93,-.35,2.18),(.93,.35,2.18),.04,metal)
for y in [-.36,.36]: rod('Handle grip',(.93,y-.095,2.18),(.93,y+.095,2.18),.057,black)
rod('Seat post',(-.63,0,1.76),(-.68,0,2.02),.04,metal)
sphere('Saddle',(-.70,0,2.03),(.27,.17,.075),dark)
torus('Chainring',(-.1,-.12,1.02),.21,.025,metal)
rod('Chain upper',(-1.45,-.12,.95),(-.10,-.12,1.22),.014,dark,8)
rod('Chain lower',(-1.45,-.12,.71),(-.10,-.12,.82),.014,dark,8)

# Pelican silhouette: large curved neck, long bill and distinctive hanging throat pouch.
sphere('Pelican body',(-.67,0,2.44),(.72,.40,.53),cream)
sphere('Breast',(-.18,0,2.54),(.40,.34,.46),white)
sphere('Neck',(-.12,0,2.94),(.22,.23,.59),white)
sphere('Head',(-.04,0,3.42),(.34,.27,.32),white)
for y in [-.266,.266]:
    sphere('Eye surround',(.055,y,3.49),(.135,.033,.14),white)
    sphere('Eye',(.09,y*1.12,3.49),(.055,.035,.06),black)
    sphere('Eye glint',(.106,y*1.23,3.515),(.015,.012,.017),white)
# tapered upper bill made from a custom mesh
verts=[(.16,-.19,3.38),(.16,.19,3.38),(.16,-.18,3.28),(.16,.18,3.28),(1.32,-.045,3.31),(1.32,.045,3.31),(1.32,-.04,3.25),(1.32,.04,3.25)]
faces=[(0,1,5,4),(2,6,7,3),(0,4,6,2),(1,3,7,5),(4,5,7,6),(0,2,3,1)]
me=bpy.data.meshes.new('Beak mesh'); me.from_pydata(verts,[],faces); me.update(); ob=bpy.data.objects.new('Long golden bill',me); bpy.context.collection.objects.link(ob); assign(ob,orange)
bevel=ob.modifiers.new('Soft bill edges','BEVEL'); bevel.width=.055; bevel.segments=3
ob.modifiers.new('Weighted normals','WEIGHTED_NORMAL')
o=sphere('Hanging pelican pouch',(.66,0,3.15),(.57,.145,.19),pouch); o.rotation_euler[1]=-.12
for y in [-.37,.37]:
    w=sphere('Folded wing',(-.77,y,2.53),(.48,.075,.29),wing); w.rotation_euler[1]=-.15
    for i in range(3):
        feather=sphere('Wing feather',(-1.00+i*.17,y*1.16,2.42),(.23,.032,.07),cream); feather.rotation_euler[1]=-.25
for i in range(3):
    f=sphere('Tail feather',(-1.35,(-1+i)*.12,2.56),(.28,.085,.08),cream); f.rotation_euler[1]=-.3

# Each leg follows a rotating pedal; the rods are updated and keyed at eight positions.
legs=[]
for side in [-1,1]:
    y=side*.24
    upper=rod('Leg upper',(-.65,y,2.12),(-.45,y,1.65),.045,orange)
    lower=rod('Leg lower',(-.45,y,1.65),(-.1,y,1.3),.04,orange)
    foot=sphere('Webbed foot',(-.1,y,1.3),(.17,.105,.045),orange)
    pedal=rod('Pedal',(-.2,y,1.25),(.05,y,1.25),.04,black)
    crankrod=rod('Crank arm',(-.1,y,1.02),(-.1,y,1.29),.035,metal)
    legs.append((side,upper,lower,foot,pedal,crankrod))
def key_rod(o,a,b,frame):
    a,b=Vector(a),Vector(b); delta=b-a
    base_length=max(v.co.z for v in o.data.vertices)-min(v.co.z for v in o.data.vertices)
    o.location=(a+b)/2; o.rotation_euler=delta.to_track_quat('Z','Y').to_euler(); o.scale.z=delta.length / base_length
    o.keyframe_insert(data_path='location',frame=frame); o.keyframe_insert(data_path='rotation_euler',frame=frame); o.keyframe_insert(data_path='scale',frame=frame)
for frame in range(1,98,6):
    a=math.tau*(frame-1)/48
    for side,upper,lower,foot,pedal,crankrod in legs:
        ang=a+(math.pi if side==1 else 0); y=side*.24
        p=Vector((-.1+.27*math.sin(ang),y,1.02+.27*math.cos(ang)))
        hip=Vector((-.64,y,2.12)); knee=Vector((-.63+.15*math.sin(ang),y,1.58+.10*math.cos(ang)))
        key_rod(upper,hip,knee,frame); key_rod(lower,knee,p,frame); key_rod(crankrod,(-.1,y,1.02),p,frame)
        foot.location=p+Vector((.09,0,.045)); foot.keyframe_insert(data_path='location',frame=frame)
        pedal.location=p; pedal.keyframe_insert(data_path='location',frame=frame)

# Gentle decorative setting and studio illumination.
bpy.ops.mesh.primitive_plane_add(size=200,location=(0,0,-.015)); assign(bpy.context.object,ground); bpy.context.object.name='Ground'
for x,y,s in [(-3,1,.20),(-2.7,2,.13),(2.8,1.4,.18),(3.1,3,.12),(-3.5,-1,.11)]:
    sphere('Pebble',(x,y,.05),(s,s*.72,s*.35),white)
world=bpy.context.scene.world; world.color=(.34,.55,.59)
world.use_nodes=True; world.node_tree.nodes['Background'].inputs[0].default_value=(.46,.72,.75,1); world.node_tree.nodes['Background'].inputs[1].default_value=.8
def area(name,loc,energy,size):
    bpy.ops.object.light_add(type='AREA',location=loc); l=bpy.context.object; l.name=name; l.data.energy=energy; l.data.shape='DISK'; l.data.size=size; l.rotation_euler=(Vector((0,0,1.5))-l.location).to_track_quat('-Z','Y').to_euler()
area('Large softbox',(-3,-4,7),600,5); area('Fill',(4,-1,5),450,4); area('Rim',(1,4,6),650,3)
bpy.ops.object.camera_add(location=(5.4,-10,4.6)); cam=bpy.context.object; cam.rotation_euler=(Vector((0,0,1.77))-cam.location).to_track_quat('-Z','Y').to_euler(); cam.data.type='ORTHO'; cam.data.ortho_scale=5.8
scene=bpy.context.scene; scene.camera=cam; scene.frame_start=1; scene.frame_end=96; scene.render.fps=24; scene.frame_set(1)
for obj in bpy.data.objects:
    if obj.animation_data and obj.animation_data.action:
        try:
            for fc in obj.animation_data.action.fcurves:
                for key in fc.keyframe_points: key.interpolation='LINEAR'
        except AttributeError: pass
scene.render.engine='CYCLES'; scene.cycles.samples=24
scene.render.resolution_x=960; scene.render.resolution_y=960; scene.render.resolution_percentage=100
scene.view_settings.view_transform='AgX'
scene.render.image_settings.file_format='PNG'; scene.render.filepath=os.path.join(os.path.dirname(__file__),'pelican_cycle_20261222_0210.png')
for area_obj in bpy.context.screen.areas:
    if area_obj.type=='VIEW_3D':
        area_obj.spaces.active.region_3d.view_perspective='CAMERA'
bpy.context.preferences.filepaths.save_version=0
bpy.ops.wm.save_as_mainfile(filepath=os.path.join(os.path.expanduser('~'),'Desktop','Pelican Bicycle.blend'))
bpy.ops.render.render(write_still=True)
