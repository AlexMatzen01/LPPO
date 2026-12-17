import bpy
import os

WORKSPACE = "/home/alex/Documents/lppo"
IMAGE = os.path.join(WORKSPACE, "Untitled-1.png")
OUTPUT = os.path.join(WORKSPACE, "christmas_ornament.glb")


def clear_scene():
    bpy.ops.object.select_all(action="SELECT")
    bpy.ops.object.delete(use_global=False)
    for block in bpy.data.meshes:
        bpy.data.meshes.remove(block)
    for block in bpy.data.materials:
        bpy.data.materials.remove(block)
    for block in bpy.data.textures:
        bpy.data.textures.remove(block)
    for block in bpy.data.images:
        bpy.data.images.remove(block)


def load_image(path):
    img = bpy.data.images.load(path)
    img.colorspace_settings.name = "sRGB"
    return img


def make_mat(name, img_path, metallic=0.2, roughness=0.5):
    mat = bpy.data.materials.new(name=name)
    mat.use_nodes = True
    nodes = mat.node_tree.nodes
    links = mat.node_tree.links
    bsdf = nodes.get("Principled BSDF")

    tex = nodes.new("ShaderNodeTexImage")
    tex.image = load_image(img_path)
    tex.location = (-400, 0)

    mapping = nodes.new("ShaderNodeMapping")
    mapping.location = (-800, 0)

    coord = nodes.new("ShaderNodeTexCoord")
    coord.location = (-1200, 0)

    links.new(coord.outputs["UV"], mapping.inputs["Vector"])
    links.new(mapping.outputs["Vector"], tex.inputs["Vector"])
    links.new(tex.outputs["Color"], bsdf.inputs["Base Color"])
    links.new(tex.outputs["Alpha"], bsdf.inputs["Alpha"])

    bsdf.inputs["Metallic"].default_value = metallic
    bsdf.inputs["Roughness"].default_value = roughness

    mat.blend_method = "CLIP"
    mat.use_backface_culling = True
    return mat


def assign(obj, mat):
    if obj.data.materials:
        obj.data.materials[0] = mat
    else:
        obj.data.materials.append(mat)


def body():
    bpy.ops.mesh.primitive_uv_sphere_add(radius=1.0, segments=64, ring_count=32)
    o = bpy.context.active_object
    o.name = "OrnamentBody"
    bpy.ops.object.shade_smooth()
    return o


def hat():
    bpy.ops.mesh.primitive_cone_add(vertices=32, radius1=0.35, radius2=0.02, depth=0.9)
    o = bpy.context.active_object
    o.name = "SantaHat"
    o.location = (0, 0, 1.45)
    bpy.ops.object.shade_smooth()
    return o


def pompom():
    bpy.ops.mesh.primitive_uv_sphere_add(radius=0.09, segments=32, ring_count=16)
    o = bpy.context.active_object
    o.name = "PomPom"
    o.location = (0.12, 0.3, 0.65)
    return o


def arm(side):
    bpy.ops.mesh.primitive_cylinder_add(vertices=24, radius=0.16, depth=1.6)
    o = bpy.context.active_object
    o.name = f"Arm{'R' if side > 0 else 'L'}"
    o.location = (side * 1.15, 0, 0.05)
    o.rotation_euler = (0, 0, side * 0.35)
    bpy.ops.object.shade_smooth()
    return o


def hand(side):
    bpy.ops.mesh.primitive_ico_sphere_add(subdivisions=3, radius=0.22)
    o = bpy.context.active_object
    o.name = f"Hand{'R' if side > 0 else 'L'}"
    o.location = (side * 1.85, 0, -1.1)
    return o


def leg(side):
    bpy.ops.mesh.primitive_cylinder_add(vertices=24, radius=0.2, depth=1.3)
    o = bpy.context.active_object
    o.name = f"Leg{'R' if side > 0 else 'L'}"
    o.location = (side * 0.5, 0, -1.5)
    bpy.ops.object.shade_smooth()
    return o


def foot(side):
    bpy.ops.mesh.primitive_cone_add(vertices=24, radius1=0.28, radius2=0.02, depth=0.35)
    o = bpy.context.active_object
    o.name = f"Foot{'R' if side > 0 else 'L'}"
    o.location = (side * 0.5, 0, -2.2)
    o.rotation_euler = (1.5708, 0, 0)
    return o


def bow():
    bpy.ops.mesh.primitive_torus_add(major_segments=24, minor_segments=12, major_radius=0.25, minor_radius=0.04)
    o = bpy.context.active_object
    o.name = "Bow"
    o.location = (0, 0, 0.35)
    o.rotation_euler = (0, 0, 0.7854)
    return o


def main():
    clear_scene()

    mat = make_mat("OrnamentMat", IMAGE, metallic=0.1, roughness=0.55)

    objs = [
        body(),
        hat(),
        pompom(),
        arm(1), arm(-1),
        hand(1), hand(-1),
        leg(1), leg(-1),
        foot(1), foot(-1),
        bow(),
    ]

    for o in objs:
        assign(o, mat)

    bpy.context.view_layer.objects.active = objs[0]
    bpy.ops.object.select_all(action="SELECT")

    bpy.ops.export_scene.gltf(
        filepath=OUTPUT,
        export_format="GLB",
        use_selection=True,
        export_materials="EXPORT",
        export_apply=True,
        export_yup=True,
    )

    print(f"Exported GLB to {OUTPUT}")


if __name__ == "__main__":
    main()
