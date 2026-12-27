import { BufferAttribute, BufferGeometry, Mesh, OrthographicCamera, Scene, ShaderMaterial, WebGLRenderer } from 'three';
import data from '../assets/brand/model/chibi.bin';

// Undo the byte-plane layout and deltas from scripts/render-chibi.py.
function figure() {
  const count = new DataView(data.buffer, data.byteOffset).getUint32(0, true);
  let offset = 4;
  function readStream(Type, rows, columns) {
    const values = new Type(rows * columns);
    const bytes = new Uint8Array(values.buffer);
    const stride = columns * Type.BYTES_PER_ELEMENT;
    for (let i = 0; i < stride; i++) {
      for (let j = i; j < bytes.length; j += stride) bytes[j] = data[offset++];
    }
    for (let i = columns; i < values.length; i++) values[i] += values[i - columns];
    return values;
  }

  const positions = readStream(Int16Array, count, 3);
  const surface = readStream(Int8Array, count, 4);
  const paint = readStream(Uint8Array, count, 4);
  const indices = readStream(Uint16Array, (data.length - offset) / 2, 1);
  const geometry = new BufferGeometry();
  geometry.setAttribute('position', new BufferAttribute(positions, 3));
  geometry.setAttribute('surface', new BufferAttribute(surface, 4));
  geometry.setAttribute('paint', new BufferAttribute(paint, 4, true));
  geometry.setIndex(new BufferAttribute(indices, 1));
  return geometry;
}

// Soft studio lights in view space. The color and contact shading travel with
// the figure, while the highlights move across the enamel and the velvet.
const vertexShader = `
  uniform float blink;
  attribute vec4 surface;
  attribute vec4 paint;
  varying vec3 axis;
  varying vec4 pigment;
  varying float finish;
  varying float height;
  void main() {
    axis = normalMatrix * (surface.xyz / 127.0);
    pigment = paint;
    finish = surface.w;
    height = position.z / 4096.0;
    // On the unlit eyes, surface.xyz holds the lid offset at 1/256 scale.
    // Packed positions use 1/4096, so each step spans 16 position units.
    vec3 pose = position;
    if (finish == 4.0) pose += surface.xyz * (16.0 * blink);
    gl_Position = projectionMatrix * modelViewMatrix * vec4(pose, 1.0);
  }
`;
const fragmentShader = `
  varying vec3 axis;
  varying vec4 pigment;
  varying float finish;
  varying float height;
  void main() {
    if (abs(finish - 4.0) < 0.5) {
      gl_FragColor = vec4(0.92, 0.87, 0.83, 1.0);
      return;
    }
    vec3 n = normalize(axis);
    float key = max(0.0, dot(n, vec3(-0.72, 0.60, 0.35)));
    float fill = max(0.0, dot(n, vec3(0.40, 0.26, 0.88)));
    float moon = max(0.0, dot(n, vec3(0.66, 0.56, -0.50)));
    float gold = max(0.0, dot(n, vec3(-0.82, 0.26, -0.50)));
    // Material numbers come from the named surfaces in chibi.blend.
    float gloss = abs(finish - 5.0) < 0.5 ? 1.0 : 0.0;
    vec3 light = vec3(0.47, 0.44, 0.52)
      + vec3(0.39, 0.35, 0.29) * key + vec3(0.29, 0.29, 0.37) * fill;
    vec3 color = pigment.rgb * light;
    if (abs(finish - 3.0) < 0.5) color = mix(color, vec3(0.79, 0.76, 0.74), 0.55);
    color += vec3(0.40, 0.36, 0.51) * moon + vec3(0.47, 0.27, 0.15) * gold;
    float edge = pow(1.0 - clamp(n.z, 0.0, 1.0), 3.0);
    vec3 rim = vec3(0.34, 0.32, 0.39) * max(n.x, 0.0) + vec3(0.4, 0.25, 0.13) * max(-n.x, 0.0);
    color += edge * rim * max(0.0, n.y + 0.65);
    float shine = pow(max(0.0, dot(n, vec3(-0.44, 0.37, 0.816))), mix(12.0, 42.0, gloss));
    color += vec3(1.0, 0.86, 0.78) * shine * mix(0.067, 0.5, gloss);
    color += vec3(0.35, 0.34, 0.38) * pow(fill, 12.0) * (0.13 + gloss);
    color += vec3(0.21, 0.20, 0.29) * pow(max(0.0, dot(n, vec3(0.55, 0.69, 0.47))), 12.0);
    color += vec3(0.06, 0.015, 0.02) * max(0.0, -n.y);
    color += vec3(0.125, 0.014, 0.024) * (1.0 - smoothstep(0.0, 0.95, height));
    if (abs(finish - 6.0) < 0.5) {
      color += vec3(0.11, 0.17, 0.16) * max(n.y, 0.0);
      color += vec3(0.015, 0.035, 0.035);
    }
    color += gloss * vec3(0.09, 0.11, 0.05);
    color *= 0.32 + 0.68 * pigment.a;
    gl_FragColor = vec4(color, 1.0);
  }
`;

export function createViewer(canvas) {
  const context = canvas.getContext('webgl2', { antialias: true, alpha: true, powerPreference: 'low-power' });
  if (!context) return null;
  const renderer = new WebGLRenderer({ canvas, context, alpha: true });
  const scene = new Scene();
  const uniforms = { blink: { value: 0 } };
  const model = new Mesh(figure(), new ShaderMaterial({ vertexShader, fragmentShader, uniforms }));
  model.scale.setScalar(1 / 4096);
  scene.add(model);

  // Match the Z-up orthographic camera of the Blender portrait.
  const camera = new OrthographicCamera(-2.79, 2.79, 2.79, -2.79, 0.1, 30);
  camera.up.set(0, 0, 1);
  camera.position.set(4.68, -14, 4.29);
  camera.lookAt(0.13, 0, 2.42);

  return (angle, width, blink = 0) => {
    const size = Math.min(1024, Math.round(width * Math.max(1.5, Math.min(devicePixelRatio, 2))));
    if (canvas.width !== size) renderer.setSize(size, size, false);
    uniforms.blink.value = blink;
    model.rotation.z = angle;
    renderer.render(scene, camera);
  };
}
