"""Run in Blender 5.2 with assets/brand/model/chibi.blend open, from the repo root."""

import math
from pathlib import Path
import tempfile

import bpy
import numpy as np

dest = Path("assets/brand/model").resolve()
scene = bpy.context.scene
root = scene.objects["Chibi • turn here"]
start = root.rotation_euler.z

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

# The 8 x 6 atlas is only requested on interaction. Copy the scene-linear
# premultiplied pixels in Blender's bottom-up order and apply AgX once on export.
size, cols, rows = 512, 8, 6
scene.render.resolution_x = scene.render.resolution_y = size
scene.cycles.samples = 12
settings.file_format = "OPEN_EXR"
settings.color_depth = "16"
pixels = np.empty((rows * size, cols * size, 4), dtype=np.float32)
with tempfile.TemporaryDirectory() as temp:
    path = str(Path(temp) / "angle.exr")
    scene.render.filepath = path
    for i in range(rows * cols):
        root.rotation_euler.z = start + i * math.tau / (rows * cols)
        bpy.ops.render.render(write_still=True)
        frame = bpy.data.images.load(path)
        data = np.empty(size * size * 4, dtype=np.float32)
        frame.pixels.foreach_get(data)
        y, x = (rows - 1 - i // cols) * size, (i % cols) * size
        pixels[y:y + size, x:x + size] = data.reshape((size, size, 4))
        bpy.data.images.remove(frame)
root.rotation_euler.z = start
atlas = bpy.data.images.new("Turntable", width=cols * size, height=rows * size, alpha=True, float_buffer=True)
atlas.alpha_mode = "PREMUL"
atlas.pixels.foreach_set(pixels.ravel())
atlas.update()
settings.file_format = "WEBP"
settings.quality = 86
atlas.save_render(str(dest / "turntable.webp"), scene=scene)
