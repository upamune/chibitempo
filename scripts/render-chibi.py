"""Run in Blender 5.2 with assets/brand/model/chibi.blend open, from the repo root."""

import math
from pathlib import Path
import struct

import bpy
from mathutils import Color, Vector
from mathutils.bvhtree import BVHTree
import numpy as np

dest = Path("assets/brand/model").resolve()
scene = bpy.context.scene
root = scene.objects["Chibi • turn here"]

# Export only the figure. The studio lights and camera belong to the portrait.
bpy.ops.object.select_all(action="DESELECT")
for part in [root, *root.children_recursive]:
    part.select_set(True)
# Blender's cloth sheen weight doesn't map to glTF's sheen color. Keep the
# original roughness and base colors instead of adding a white sheen in GLB.
weights = []
for mat in bpy.data.materials:
    if mat.node_tree and (bsdf := mat.node_tree.nodes.get("Principled BSDF")):
        weight = bsdf.inputs["Sheen Weight"]
        weights.append((weight, weight.default_value))
        weight.default_value = 0
# glTF coordinates are in metres. Preserve the authored size in other viewers.
scale = root.scale.copy()
try:
    root.scale = scale * scene.unit_settings.scale_length
    bpy.context.view_layer.update()
    bpy.ops.export_scene.gltf(
        filepath=str(dest / "chibi.glb"), export_format="GLB", use_selection=True,
        export_animations=False, export_apply=True, export_texcoords=False,
    )
finally:
    root.scale = scale
    bpy.context.view_layer.update()
    for weight, value in weights:
        weight.default_value = value

scene.render.use_persistent_data = True
scene.render.film_transparent = True
settings = scene.render.image_settings
settings.file_format = "WEBP"
settings.color_mode = "RGBA"
settings.quality = 94
scene.render.filepath = str(dest / "chibi.webp")
bpy.ops.render.render(write_still=True)


# The LP draws the whole figure in one call. Keep the Z-up coordinate system
# and the pose of the portrait. Only the in-memory preview mesh is simplified.
for part in root.children_recursive:
    for modifier in part.modifiers:
        if modifier.type == "SUBSURF":
            modifier.levels = 0 if part.name.startswith("Cowl") else 1


# Fold each bright eye into the shallow arc of Chibi's sleeping expression.
# Work in eye-local space so the lids follow the tilt of the head.
def closed_eye_offset(transform, point):
    x, y, z = transform.inverted() @ point
    lid_x = x * (1.68 - 0.23 * (z / 0.24) ** 2)
    lid_z = 0.1 * z - 0.06 + 0.04 * (lid_x / 0.125) ** 2
    closed = Vector((lid_x, y, lid_z))
    return transform @ closed - point


graph = bpy.context.evaluated_depsgraph_get()
eye_offsets = {}
positions, normals, colors, surfaces, faces = [], [], [], [], []
for part in root.children_recursive:
    if part.type not in {"MESH", "CURVE"}:
        continue
    obj = part.evaluated_get(graph)
    mesh = obj.to_mesh()
    mesh.transform(obj.matrix_world)
    mesh.calc_loop_triangles()
    corners = mesh.corner_normals
    seen = {}
    for tri in mesh.loop_triangles:
        material = mesh.materials[tri.material_index] or mesh.materials[0]
        face = []
        for vertex, loop in zip(tri.vertices, tri.loops):
            n = corners[loop].vector
            key = (vertex, tuple(round(x * 127) for x in n), material)
            if key not in seen:
                seen[key] = len(positions)
                positions.append(mesh.vertices[vertex].co.copy())
                normals.append(n.copy())
                colors.append(Color(material.diffuse_color[:3]).from_scene_linear_to_srgb()[:])
                surface = int(material.name[:2])
                surfaces.append(surface)
                if surface == 4:
                    eye_offsets[seen[key]] = closed_eye_offset(obj.matrix_world, positions[-1])
            face.append(seen[key])
        faces.append(face)
    obj.to_mesh_clear()

# Bake short-range contact shadows once. Sample a Fibonacci sphere and
# weight the visible hemisphere by the cosine to the surface normal.
# The glowing eyes move. Baking their open silhouettes would leave dark
# streaks on the cheeks when the eyes close.
occluders = [face for face in faces if face[0] not in eye_offsets]
tree = BVHTree.FromPolygons(positions, occluders, all_triangles=True)
rays = []
for i in range(128):
    z = (2 * i + 1) / 128 - 1
    r = math.sqrt(1 - z * z)
    a = i * math.pi * (3 - math.sqrt(5))
    rays.append(Vector((r * math.cos(a), r * math.sin(a), z)))


def occlusion(point, normal):
    origin = point + normal * 0.003
    shadow = 0
    for ray in rays:
        cosine = normal.dot(ray)
        if cosine > 0:
            distance = tree.ray_cast(origin, ray, 0.55)[3]
            if distance is not None:
                shadow += cosine * (1 - distance / 0.55)
    return max(0, 1 - shadow * 4 / len(rays))


# Separate the byte planes of each delta-coded stream so HTTP compression
# can collapse runs of similar values. See readStream in website/chibi.js.
def write_stream(out, values):
    deltas = np.diff(values, axis=0, prepend=values.dtype.type(0))
    deltas.astype(values.dtype).view("u1").reshape(len(values), -1).T.tofile(out)


ambient = [occlusion(p, n) for p, n in zip(positions, normals)]
# Emissive eyes need no lighting normals. Reuse those three signed bytes for
# the displacement to the closed pose, with 1/256 scene-unit precision.
vectors = np.rint(np.array(normals) * 127)
for index, offset in eye_offsets.items():
    vectors[index] = np.rint(np.array(offset) * 256)
assert np.abs(vectors).max() <= 127
assert len(positions) < 65536 and np.abs(positions).max() < 8
with (dest / "chibi.bin").open("wb") as out:
    out.write(struct.pack("<I", len(positions)))
    write_stream(out, np.rint(np.array(positions) * 4096).astype("<i2"))
    write_stream(out, np.column_stack((vectors, surfaces)).astype("i1"))
    write_stream(out, np.rint(np.column_stack((colors, ambient)) * 255).clip(0, 255).astype("u1"))
    write_stream(out, np.array(faces, dtype="<u2").ravel())
print(f"Chibi: {len(positions)} vertices, {len(faces)} triangles")
