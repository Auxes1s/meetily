import { invoke } from '@tauri-apps/api/core';
import { closeHistory } from '@tiptap/pm/history';
import type { BlockNoteEditor, PartialBlock } from '@blocknote/core';

export const NOTE_IMAGE_ACCEPT = '.png,.jpg,.jpeg,.webp,image/png,image/jpeg,image/webp';
const MAX_IMAGE_BYTES = 20 * 1024 * 1024;
const imageTypes = { png: 'image/png', jpg: 'image/jpeg', webp: 'image/webp' } as const;
const imageReference = /^meetily-image:\/\/([0-9a-f]{64}\.(png|jpg|webp))$/;
const unavailableImage = 'data:image/svg+xml,' + encodeURIComponent(
  '<svg xmlns="http://www.w3.org/2000/svg" width="260" height="52" viewBox="0 0 260 52"><rect width="260" height="52" rx="6" fill="#ecece8"/><text x="16" y="32" font-family="sans-serif" font-size="15" fill="#333">Image unavailable</text></svg>',
);

export function pastedImageFiles(clipboard: DataTransfer | null): File[] {
  if (!clipboard) return [];
  const items = Array.from(clipboard.items ?? []).flatMap(item => {
    const file = item.kind === 'file' ? item.getAsFile() : null;
    return file ? [file] : [];
  });
  return (items.length ? items : Array.from(clipboard.files))
    .filter(file => file.type.startsWith('image/') || /\.(png|jpe?g|webp|gif|heic|svg)$/i.test(file.name));
}

async function imageType(file: File) {
  const header = new Uint8Array(await file.slice(0, 12).arrayBuffer());
  if ([137, 80, 78, 71, 13, 10, 26, 10].every((byte, i) => header[i] === byte)) return imageTypes.png;
  if (header[0] === 255 && header[1] === 216 && header[2] === 255) return imageTypes.jpg;
  if (String.fromCharCode(...header.subarray(0, 4)) === 'RIFF'
    && String.fromCharCode(...header.subarray(8, 12)) === 'WEBP') return imageTypes.webp;
  throw new Error('Choose a PNG, JPEG, or WebP image.');
}

function readBase64(image: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve((reader.result as string).split(',', 2)[1]);
    reader.onerror = () => reject(new Error('The image file could not be read.'));
    reader.readAsDataURL(image);
  });
}

export async function importNoteImage(meetingId: string, file: File): Promise<PartialBlock> {
  if (file.size > MAX_IMAGE_BYTES) throw new Error('Choose an image that is 20 MiB or smaller.');
  const image = new Blob([file], { type: await imageType(file) });
  const preview = URL.createObjectURL(image);
  try {
    const element = new Image();
    element.src = preview;
    await element.decode();
  } catch {
    throw new Error('The image could not be opened. Try copying it again or choosing another file.');
  } finally {
    URL.revokeObjectURL(preview);
  }
  const id = await invoke<string>('api_import_note_image', { meetingId, dataBase64: await readBase64(image) });
  return { type: 'image', props: { url: `meetily-image://${id}`, name: file.name || 'Screenshot' } };
}

export function insertNoteImages(editor: BlockNoteEditor, anchorId: string, images: PartialBlock[], focus: boolean) {
  const anchor = editor.getBlock(anchorId);
  if (!anchor || !images.length) return false;
  editor.transact(transaction => {
    closeHistory(transaction);
    const [first, ...remaining] = images;
    const inserted = anchor.type === 'paragraph' && !anchor.content.length && !anchor.children.length
      ? editor.replaceBlocks([anchor], [{ ...first, id: anchorId }, ...remaining]).insertedBlocks
      : editor.insertBlocks(images, anchor, 'after');
    if (focus) {
      const last = inserted[inserted.length - 1];
      const next = editor.getNextBlock(last);
      const target = next && Array.isArray(next.content) ? next : editor.insertBlocks([{ type: 'paragraph' }], last, 'after')[0];
      editor.setTextCursorPosition(target, 'start');
    }
  });
  editor.transact(closeHistory);
  if (focus) editor.focus();
  return true;
}

export function createNoteImageResolver() {
  const previews = new Map<string, Promise<string>>();
  let disposed = false;
  return {
    async resolve(url: string) {
      if (!url.startsWith('meetily-image:')) return url;
      const match = imageReference.exec(url);
      if (!match || disposed) return unavailableImage;
      const [, imageId, extension] = match;
      let preview = previews.get(imageId);
      if (!preview) {
        preview = invoke<ArrayBuffer | number[]>('api_get_note_image', { imageId }).then(bytes => {
          if (disposed) return unavailableImage;
          const body = bytes instanceof ArrayBuffer ? bytes : new Uint8Array(bytes);
          return URL.createObjectURL(new Blob([body], { type: imageTypes[extension as keyof typeof imageTypes] }));
        }).catch(() => unavailableImage);
        previews.set(imageId, preview);
      }
      return preview;
    },
    dispose() {
      disposed = true;
      for (const preview of previews.values()) {
        void preview.then(url => { if (url.startsWith('blob:')) URL.revokeObjectURL(url); });
      }
      previews.clear();
    },
  };
}
