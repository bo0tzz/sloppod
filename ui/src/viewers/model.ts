import {
  AmbientLight,
  Box3,
  BufferAttribute,
  BufferGeometry,
  Color,
  DirectionalLight,
  GridHelper,
  Group,
  Mesh,
  MeshStandardMaterial,
  PerspectiveCamera,
  Scene,
  SRGBColorSpace,
  Sphere,
  Vector3,
  WebGLRenderer,
} from 'three';
import { OrbitControls } from 'three/addons/controls/OrbitControls.js';
import type { Show } from './main.ts';
import { formatOf, parse3mf, type ModelFormat, type ParsedModel } from './model-parse.ts';
import ModelWorker from './model-worker.ts?worker';

const DEFAULT_COLOR = '#7c9cc4';

function inWorker(format: Exclude<ModelFormat, '3mf'>, bytes: ArrayBuffer): Promise<ParsedModel> {
  const worker = new ModelWorker();
  return new Promise<ParsedModel>((resolve, reject) => {
    worker.onmessage = (event: MessageEvent<{ model?: ParsedModel; error?: string }>) =>
      event.data.model ? resolve(event.data.model) : reject(new Error(event.data.error ?? 'parsing failed'));
    worker.onerror = (event) => reject(new Error(event.message || 'parsing failed'));
    worker.postMessage({ format, buffer: bytes }, [bytes]);
  }).finally(() => worker.terminate());
}

const css = (name: string) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

const size = (value: number) => String(Number(value.toFixed(value >= 100 ? 0 : value >= 10 ? 1 : 2)));

export const show: Show = async (root, bytes, name, inline) => {
  const format = formatOf(name);
  if (!format) throw new Error('not an STL, OBJ or 3MF file');
  const model = format === '3mf' ? await parse3mf(bytes) : await inWorker(format, bytes);

  const renderer = new WebGLRenderer({ antialias: true, alpha: true });
  renderer.setPixelRatio(Math.min(devicePixelRatio, 2));
  root.append(renderer.domElement);

  const group = new Group();
  for (const part of model.meshes) {
    const geometry = new BufferGeometry();
    geometry.setAttribute('position', new BufferAttribute(part.positions, 3));
    if (part.colors) geometry.setAttribute('color', new BufferAttribute(part.colors, 3));
    geometry.computeVertexNormals();
    const color = part.color ? new Color().setRGB(...part.color, SRGBColorSpace) : new Color(DEFAULT_COLOR);
    const material = new MeshStandardMaterial({ color, vertexColors: part.colors !== null, roughness: 0.6, metalness: 0.05 });
    group.add(new Mesh(geometry, material));
  }
  // STL and 3MF are Z-up, as slicers and CAD have them; three.js is Y-up, as OBJ usually is.
  if (format !== 'obj') group.rotation.x = -Math.PI / 2;
  group.updateMatrixWorld(true);
  const box = new Box3().setFromObject(group);
  const center = box.getCenter(new Vector3());
  group.position.set(-center.x, -box.min.y, -center.z);
  group.updateMatrixWorld(true);
  const bounds = new Box3().setFromObject(group);
  const sphere = bounds.getBoundingSphere(new Sphere());
  const radius = Math.max(sphere.radius, 1e-3);

  const scene = new Scene();
  scene.add(group);
  const footprint = Math.max(bounds.max.x - bounds.min.x, bounds.max.z - bounds.min.z);
  const step = 10 ** Math.floor(Math.log10(Math.max(footprint, 1e-3)));
  const extent = Math.ceil((footprint * 1.5) / step) * step;
  scene.add(new GridHelper(extent, Math.round(extent / step), css('--grid-center'), css('--grid')));
  scene.add(new AmbientLight(0xffffff, 1.2));

  const camera = new PerspectiveCamera(40, 1, radius / 100, radius * 100);
  const key = new DirectionalLight(0xffffff, 2.2);
  key.position.set(1, 2, 1.5);
  camera.add(key);
  scene.add(camera);

  const controls = new OrbitControls(camera, renderer.domElement);
  if (inline) {
    controls.enableZoom = false;
    renderer.domElement.style.touchAction = 'pan-y';
  }
  const target = sphere.center.clone();
  const home = () => {
    // Framed to the narrower of the two fields of view, so a wide model fits a portrait pane too.
    const aspect = root.clientWidth / Math.max(root.clientHeight, 1) || 1;
    const vertical = (camera.fov * Math.PI) / 180;
    const horizontal = 2 * Math.atan(Math.tan(vertical / 2) * aspect);
    const distance = radius / Math.sin(Math.min(vertical, horizontal) / 2);
    camera.position.copy(target).add(new Vector3(1, 0.8, 1.2).normalize().multiplyScalar(distance * 1.1));
    controls.target.copy(target);
    controls.update();
  };
  const render = () => renderer.render(scene, camera);
  controls.addEventListener('change', render);
  renderer.domElement.addEventListener('dblclick', home);
  new ResizeObserver(() => {
    const { clientWidth: width, clientHeight: height } = root;
    renderer.setSize(width, height);
    camera.aspect = width / Math.max(height, 1);
    camera.updateProjectionMatrix();
    render();
  }).observe(root);
  home();

  const scale = model.mmPerUnit ?? 1;
  const [x, y, z] = [0, 1, 2].map((axis) => (model.max[axis] - model.min[axis]) * scale);
  const unit = model.mmPerUnit === null ? '' : ' mm';
  const triangles = model.triangles.toLocaleString('en');
  return {
    summary: `${size(x)} × ${size(y)} × ${size(z)}${unit} · ${triangles} triangles`,
    detail: { triangles: String(model.triangles), format },
  };
};
