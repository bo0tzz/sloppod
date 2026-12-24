// Parsing 3D models into plain arrays: in a worker (`model-worker.ts`) for STL and OBJ, on the page for 3MF, whose
// loader needs `DOMParser`, which workers lack.
import { BufferGeometry, Color, Mesh, type Object3D } from 'three';
import { OBJLoader } from 'three/addons/loaders/OBJLoader.js';
import { STLLoader } from 'three/addons/loaders/STLLoader.js';

export type ModelFormat = 'stl' | 'obj' | '3mf';

/** One mesh, its triangles' vertices in the model's own space, unindexed. */
export type ParsedMesh = {
  positions: Float32Array;
  /** Per vertex, as the file gives them (an STL's facet colours, an OBJ's `v x y z r g b`). */
  colors: Float32Array | null;
  /** Its material's colour, as sRGB components in 0–1. */
  color: [number, number, number] | null;
};

export type ParsedModel = { meshes: ParsedMesh[]; triangles: number; min: [number, number, number]; max: [number, number, number] };

export function formatOf(name: string): ModelFormat | null {
  const extension = name.slice(name.lastIndexOf('.') + 1).toLowerCase();
  return extension === 'stl' || extension === 'obj' || extension === '3mf' ? extension : null;
}

function flatten(root: Object3D): ParsedMesh[] {
  root.updateMatrixWorld(true);
  const meshes: ParsedMesh[] = [];
  root.traverse((node) => {
    if (!(node instanceof Mesh)) return;
    const source = node.geometry as BufferGeometry;
    const geometry = (source.index ? source.toNonIndexed() : source.clone()).applyMatrix4(node.matrixWorld);
    const material = Array.isArray(node.material) ? node.material[0] : node.material;
    const color = material && 'color' in material && material.color instanceof Color ? material.color.clone().convertLinearToSRGB() : null;
    const colors = geometry.getAttribute('color');
    meshes.push({
      positions: new Float32Array(geometry.getAttribute('position').array),
      colors: colors && colors.itemSize === 3 ? new Float32Array(colors.array) : null,
      color: color ? [color.r, color.g, color.b] : null,
    });
  });
  return meshes;
}

function summarize(meshes: ParsedMesh[]): ParsedModel {
  const min: [number, number, number] = [Infinity, Infinity, Infinity];
  const max: [number, number, number] = [-Infinity, -Infinity, -Infinity];
  let vertices = 0;
  for (const { positions } of meshes) {
    vertices += positions.length / 3;
    for (let i = 0; i < positions.length; i += 3) {
      for (let axis = 0; axis < 3; axis++) {
        const value = positions[i + axis];
        if (value < min[axis]) min[axis] = value;
        if (value > max[axis]) max[axis] = value;
      }
    }
  }
  if (vertices === 0) throw new Error('it has no triangles');
  return { meshes, triangles: Math.floor(vertices / 3), min, max };
}

export function parseStl(buffer: ArrayBuffer): ParsedModel {
  const geometry = new STLLoader().parse(buffer);
  const colors = geometry.getAttribute('color');
  return summarize([
    {
      positions: new Float32Array(geometry.getAttribute('position').array),
      colors: colors ? new Float32Array(colors.array) : null,
      color: null,
    },
  ]);
}

export function parseObj(buffer: ArrayBuffer): ParsedModel {
  return summarize(flatten(new OBJLoader().parse(new TextDecoder().decode(buffer))));
}

export async function parse3mf(buffer: ArrayBuffer): Promise<ParsedModel> {
  const { ThreeMFLoader } = await import('three/addons/loaders/3MFLoader.js');
  return summarize(flatten(new ThreeMFLoader().parse(buffer)));
}

/** The arrays a parsed model holds, to transfer from a worker rather than copy. */
export const transferables = (model: ParsedModel) =>
  model.meshes.flatMap((mesh) => (mesh.colors ? [mesh.positions.buffer, mesh.colors.buffer] : [mesh.positions.buffer]));
