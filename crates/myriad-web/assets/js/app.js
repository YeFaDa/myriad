// Myriad Hub shell: state, rendering and event wiring.
// No framework — plain ES modules, DOM diffing by hand where it matters.

import { api, streamTurn } from './api.js';
import { renderMarkdown } from './markdown.js';
import { diffStat, renderDiff } from './diff.js';

const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => Array.from(root.querySelectorAll(selector));

/** Tiny hyperscript helper: `h('div', {class:'x'}, [child, 'text'])`. */
function h(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === null || value === undefined) continue;
    if (value === false) {
      // `false` means "off", not "skip": for a DOM property (hidden, disabled,
      // checked) skipping it left a previous `true` in place, and for a plain
      // attribute it left the stale value on a reused node.
      if (key in node && typeof node[key] === 'boolean') node[key] = false;
      else node.removeAttribute(key);
      continue;
    }
    if (key === 'class') node.className = value;
    else if (key === 'text') node.textContent = value;
    else if (key === 'html') node.innerHTML = value;
    else if (key.startsWith('on') && typeof value === 'function') {
      node.addEventListener(key.slice(2).toLowerCase(), value);
    } else node.setAttribute(key, value === true ? '' : value);
  }
  for (const child of [].concat(children)) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child.nodeType ? child : document.createTextNode(String(child)));
  }
  return node;
}

// COUI-Kit icon set (coui-icons), verbatim path data. Filled glyphs tint
// through currentColor; the menu tick is the kit's stroked checkmark.
const icon = (vb, body) => `<svg viewBox="0 0 ${vb} ${vb}" aria-hidden="true">${body}</svg>`;
const ICON = {
  rail: icon(24, '<path d="M8.701,5.305H2V21.351C2,21.709 2.263,22 2.586,22H8.701V5.305Z"/><path d="M10,22H11.3C11.687,22 12,21.687 12,21.3V4.8C12,3.253 10.747,2 9.2,2H2.7C2.313,2 2,2.313 2,2.7V4H9.2C9.642,4 10,4.358 10,4.8V22Z"/><path d="M16.311,10.283L20.182,7.041C20.573,6.713 21.097,7.133 20.985,7.689C20.847,8.372 20.734,9.162 20.684,10.042H23.043C23.572,10.042 24,10.47 24,10.999C24,11.527 23.572,11.956 23.043,11.956H20.687C20.725,12.632 20.806,13.42 20.983,14.302C21.095,14.857 20.573,15.284 20.183,14.957C18.892,13.877 17.602,12.796 16.311,11.715C15.896,11.368 15.896,10.63 16.311,10.283Z"/>'),
  inspector: icon(24, '<path d="M15.299,5.305H22V21.351C22,21.709 21.737,22 21.414,22H15.299V5.305Z"/><path d="M14,22H12.7C12.313,22 12,21.687 12,21.3V4.8C12,3.253 13.253,2 14.8,2H21.3C21.687,2 22,2.313 22,2.7V4H14.8C14.358,4 14,4.358 14,4.8V22Z"/><path d="M7.689,10.283L3.818,7.041C3.427,6.713 2.903,7.133 3.015,7.689C3.153,8.372 3.266,9.162 3.316,10.042H0.957C0.428,10.042 0,10.47 0,10.999C0,11.527 0.428,11.956 0.957,11.956H3.313C3.275,12.632 3.194,13.42 3.017,14.302C2.905,14.857 3.427,15.284 3.817,14.957C5.108,13.877 6.398,12.796 7.689,11.715C8.104,11.368 8.104,10.63 7.689,10.283Z"/>'),
  plus: icon(24, '<path d="M12.3,1.8C12.852,1.8 13.3,2.248 13.3,2.8V11.3H21.8C22.352,11.3 22.8,11.748 22.8,12.3C22.8,12.852 22.352,13.3 21.8,13.3H13.3V21.8C13.3,22.352 12.852,22.8 12.3,22.8C11.748,22.8 11.3,22.352 11.3,21.8V13.3H2.8C2.248,13.3 1.8,12.852 1.8,12.3C1.8,11.748 2.248,11.3 2.8,11.3H11.3V2.8C11.3,2.248 11.748,1.8 12.3,1.8Z" fill-rule="evenodd"/>'),
  close: icon(24, '<path d="M19.000000,6.400000l-1.400000,-1.400000 -5.600000,5.600000 -5.600000,-5.600000 -1.400000,1.400000 5.600000,5.600000 -5.600000,5.600000 1.400000,1.400000 5.600000,-5.600000 5.600000,5.600000 1.400000,-1.400000 -5.600000,-5.600000z"/>'),
  theme: icon(24, '<path d="M12,22C17.52,22 22,17.52 22,12 22,6.48 17.52,2 12,2 6.48,2 2,6.48 2,12 2,17.52 6.48,22 12,22ZM12,3.915c3.889,0 8,4.005 8,8.085 0,4.08 -3.927,7.992 -7.928,7.992z"/>'),
  vault: icon(24, '<path d="M4.68,5.625L4.487,6.298H4.487L4.68,5.625ZM4.165,5.785L4.713,6.221L4.165,5.785ZM5.746,5.931L5.553,6.603H5.553L5.746,5.931ZM8.244,5.507L7.893,4.901V4.901L8.244,5.507ZM9.871,3.548L9.192,3.378V3.378L9.871,3.548ZM10.139,2.472L10.818,2.642V2.642L10.139,2.472ZM10.536,2.106L10.435,1.414L10.536,2.106ZM13.464,2.106L13.565,1.414H13.565L13.464,2.106ZM13.861,2.472L14.54,2.303L14.54,2.303L13.861,2.472ZM14.129,3.547L13.45,3.717V3.717L14.129,3.547ZM15.756,5.507L15.405,6.112H15.405L15.756,5.507ZM18.254,5.931L18.061,5.258L18.254,5.931ZM19.319,5.625L19.513,6.298L19.319,5.625ZM19.835,5.785L19.287,6.221V6.221L19.835,5.785ZM21.301,8.32L20.65,8.578V8.578L21.301,8.32ZM21.183,8.847L21.669,9.351L21.669,9.351L21.183,8.847ZM20.384,9.618L19.898,9.114L20.384,9.618ZM20.384,14.382L20.87,13.879V13.879L20.384,14.382ZM21.183,15.153L21.669,14.649L21.669,14.649L21.183,15.153ZM21.301,15.68L20.65,15.422V15.422L21.301,15.68ZM19.835,18.215L19.287,17.779L19.287,17.779L19.835,18.215ZM19.319,18.375L19.513,17.702L19.319,18.375ZM18.254,18.069L18.447,17.396L18.447,17.396L18.254,18.069ZM15.756,18.493L16.107,19.099H16.107L15.756,18.493ZM14.129,20.452L13.45,20.283L14.129,20.452ZM13.861,21.528L14.54,21.697L14.54,21.697L13.861,21.528ZM13.464,21.894L13.362,21.201H13.362L13.464,21.894ZM10.536,21.894L10.435,22.586H10.435L10.536,21.894ZM10.139,21.528L10.818,21.358L10.139,21.528ZM9.871,20.452L9.192,20.622H9.192L9.871,20.452ZM8.244,18.493L7.893,19.099L7.893,19.099L8.244,18.493ZM5.746,18.069L5.939,18.742H5.939L5.746,18.069ZM4.68,18.375L4.487,17.702L4.68,18.375ZM4.165,18.215L4.713,17.779L4.713,17.779L4.165,18.215ZM2.699,15.68L2.048,15.938L2.048,15.938L2.699,15.68ZM2.817,15.153L3.303,15.657H3.303L2.817,15.153ZM3.616,14.382L3.13,13.878H3.13L3.616,14.382ZM3.616,9.618L3.13,10.122H3.13L3.616,9.618ZM2.817,8.847L3.303,8.343L2.817,8.847ZM2.699,8.32L3.35,8.578L2.699,8.32ZM4.874,4.952C4.425,4.823 3.923,4.964 3.617,5.35L4.713,6.221C4.651,6.299 4.558,6.318 4.487,6.298L4.874,4.952ZM5.939,5.258L4.874,4.952L4.487,6.298L5.553,6.603L5.939,5.258ZM7.893,4.901C7.233,5.284 6.543,5.431 5.939,5.258L5.553,6.603C6.642,6.916 7.732,6.613 8.595,6.112L7.893,4.901ZM9.192,3.378C9.041,3.985 8.558,4.516 7.893,4.901L8.595,6.112C9.453,5.615 10.276,4.818 10.55,3.717L9.192,3.378ZM9.46,2.303L9.192,3.378L10.55,3.717L10.818,2.642L9.46,2.303ZM10.435,1.414C9.946,1.485 9.573,1.85 9.46,2.303L10.818,2.642C10.8,2.713 10.737,2.784 10.638,2.799L10.435,1.414ZM12,1.3C11.469,1.3 10.946,1.339 10.435,1.414L10.638,2.799C11.082,2.734 11.537,2.7 12,2.7V1.3ZM13.565,1.414C13.054,1.339 12.531,1.3 12,1.3V2.7C12.463,2.7 12.918,2.734 13.362,2.799L13.565,1.414ZM14.54,2.303C14.427,1.85 14.054,1.485 13.565,1.414L13.362,2.799C13.263,2.784 13.2,2.713 13.182,2.642L14.54,2.303ZM14.808,3.378L14.54,2.303L13.182,2.642L13.45,3.717L14.808,3.378ZM16.107,4.901C15.442,4.516 14.959,3.985 14.808,3.378L13.45,3.717C13.724,4.818 14.547,5.615 15.405,6.112L16.107,4.901ZM18.061,5.258C17.457,5.431 16.767,5.284 16.107,4.901L15.405,6.112C16.268,6.613 17.358,6.916 18.447,6.603L18.061,5.258ZM19.126,4.952L18.061,5.258L18.447,6.603L19.513,6.298L19.126,4.952ZM20.383,5.35C20.076,4.964 19.575,4.823 19.126,4.952L19.513,6.298C19.442,6.318 19.349,6.299 19.287,6.221L20.383,5.35ZM21.952,8.062C21.562,7.078 21.031,6.165 20.383,5.35L19.287,6.221C19.85,6.93 20.312,7.723 20.65,8.578L21.952,8.062ZM21.669,9.351C22.005,9.026 22.134,8.521 21.952,8.062L20.65,8.578C20.614,8.485 20.643,8.394 20.697,8.343L21.669,9.351ZM20.87,10.121L21.669,9.351L20.697,8.343L19.898,9.114L20.87,10.121ZM20.2,12C20.2,11.235 20.419,10.557 20.87,10.121L19.898,9.114C19.082,9.901 18.8,11.004 18.8,12H20.2ZM20.87,13.879C20.419,13.443 20.2,12.765 20.2,12H18.8C18.8,12.996 19.082,14.099 19.898,14.886L20.87,13.879ZM21.669,14.649L20.87,13.879L19.898,14.886L20.697,15.657L21.669,14.649ZM21.952,15.938C22.134,15.479 22.005,14.974 21.669,14.649L20.697,15.657C20.643,15.606 20.614,15.515 20.65,15.422L21.952,15.938ZM20.383,18.65C21.031,17.835 21.562,16.922 21.952,15.938L20.65,15.422C20.312,16.277 19.85,17.07 19.287,17.779L20.383,18.65ZM19.126,19.048C19.575,19.177 20.076,19.036 20.383,18.65L19.287,17.779C19.349,17.701 19.442,17.682 19.513,17.702L19.126,19.048ZM18.061,18.742L19.126,19.048L19.513,17.702L18.447,17.396L18.061,18.742ZM16.107,19.099C16.767,18.716 17.457,18.569 18.061,18.742L18.447,17.396C17.358,17.084 16.268,17.387 15.405,17.888L16.107,19.099ZM14.808,20.622C14.959,20.015 15.442,19.484 16.107,19.099L15.405,17.888C14.547,18.385 13.724,19.182 13.45,20.283L14.808,20.622ZM14.54,21.697L14.808,20.622L13.45,20.283L13.182,21.358L14.54,21.697ZM13.565,22.586C14.054,22.515 14.427,22.15 14.54,21.697L13.182,21.358C13.2,21.287 13.263,21.216 13.362,21.201L13.565,22.586ZM12,22.7C12.531,22.7 13.054,22.661 13.565,22.586L13.362,21.201C12.918,21.266 12.463,21.3 12,21.3V22.7ZM10.435,22.586C10.946,22.661 11.469,22.7 12,22.7V21.3C11.537,21.3 11.082,21.266 10.638,21.201L10.435,22.586ZM9.46,21.697C9.573,22.15 9.946,22.515 10.435,22.586L10.638,21.201C10.737,21.216 10.8,21.287 10.818,21.358L9.46,21.697ZM9.192,20.622L9.46,21.697L10.818,21.358L10.55,20.283L9.192,20.622ZM7.893,19.099C8.558,19.484 9.041,20.015 9.192,20.622L10.55,20.283C10.276,19.182 9.453,18.385 8.595,17.888L7.893,19.099ZM5.939,18.742C6.543,18.569 7.233,18.716 7.893,19.099L8.595,17.888C7.732,17.387 6.642,17.084 5.553,17.396L5.939,18.742ZM4.874,19.048L5.939,18.742L5.553,17.396L4.487,17.702L4.874,19.048ZM3.617,18.65C3.923,19.036 4.425,19.177 4.874,19.048L4.487,17.702C4.558,17.682 4.651,17.701 4.713,17.779L3.617,18.65ZM2.048,15.938C2.438,16.922 2.969,17.835 3.617,18.65L4.713,17.779C4.15,17.07 3.688,16.277 3.35,15.422L2.048,15.938ZM2.331,14.649C1.995,14.974 1.866,15.479 2.048,15.938L3.35,15.422C3.386,15.515 3.356,15.606 3.303,15.657L2.331,14.649ZM3.13,13.878L2.331,14.649L3.303,15.657L4.102,14.886L3.13,13.878ZM3.8,12C3.8,12.765 3.581,13.443 3.13,13.878L4.102,14.886C4.918,14.099 5.2,12.996 5.2,12H3.8ZM3.13,10.122C3.581,10.557 3.8,11.235 3.8,12H5.2C5.2,11.004 4.918,9.901 4.102,9.114L3.13,10.122ZM2.331,9.351L3.13,10.122L4.102,9.114L3.303,8.343L2.331,9.351ZM2.048,8.062C1.866,8.521 1.995,9.026 2.331,9.351L3.303,8.343C3.356,8.395 3.386,8.485 3.35,8.578L2.048,8.062ZM3.617,5.35C2.969,6.165 2.438,7.078 2.048,8.062L3.35,8.578C3.688,7.723 4.15,6.93 4.713,6.221L3.617,5.35ZM15.3,12C15.3,13.823 13.823,15.3 12,15.3V16.7C14.596,16.7 16.7,14.596 16.7,12H15.3ZM12,8.7C13.823,8.7 15.3,10.177 15.3,12H16.7C16.7,9.404 14.596,7.3 12,7.3V8.7ZM8.7,12C8.7,10.177 10.177,8.7 12,8.7V7.3C9.404,7.3 7.3,9.404 7.3,12H8.7ZM12,15.3C10.177,15.3 8.7,13.823 8.7,12H7.3C7.3,14.596 9.404,16.7 12,16.7V15.3Z"/>'),
  users: icon(24, '<path d="M8.072,12.834C8.508,12.834 8.937,12.87 9.356,12.934C7.651,13.834 6.271,15.189 5.511,16.9C5.398,17.155 5.146,17.688 5.051,18.238C4.986,18.616 4.992,18.987 5.064,19.347H3.958C3.521,19.347 3.052,19.352 2.665,19.266C2.193,19.16 1.787,18.913 1.506,18.438C1.265,18.031 1.18,17.609 1.284,17.154C1.366,16.795 1.568,16.443 1.717,16.173C2.836,14.142 5.317,12.834 8.072,12.834ZM8.444,4.797C8.84,4.817 9.22,4.899 9.574,5.033C9.106,5.86 8.838,6.816 8.838,7.834C8.839,9.299 9.393,10.633 10.302,11.643C9.764,11.998 9.129,12.218 8.444,12.253L8.251,12.258C6.19,12.258 4.52,10.586 4.519,8.525C4.519,6.464 6.19,4.792 8.251,4.792L8.444,4.797Z"/><path d="M14.53,13.829C17.794,13.829 20.569,15.476 21.588,17.772C21.893,18.46 22.046,18.805 21.75,19.259C21.454,19.714 20.971,19.713 20.005,19.713H9.056C8.089,19.713 7.605,19.714 7.31,19.259C7.014,18.805 7.167,18.46 7.472,17.772C8.49,15.476 11.266,13.829 14.53,13.829ZM14.534,4.286C16.493,4.286 18.082,5.874 18.082,7.833C18.082,9.793 16.493,11.38 14.534,11.38C12.575,11.38 10.986,9.793 10.986,7.833C10.986,5.874 12.575,4.286 14.534,4.286Z"/><path d="M14.53,13.829L14.53,12.979H14.53V13.829ZM21.588,17.772L22.365,17.427L22.365,17.427L21.588,17.772ZM21.75,19.259L22.462,19.723L22.463,19.723L21.75,19.259ZM20.005,19.713V20.563V19.713ZM7.31,19.259L6.597,19.723L6.597,19.723L7.31,19.259ZM7.472,17.772L6.695,17.427L6.695,17.427L7.472,17.772ZM14.534,4.286L14.534,3.436H14.534V4.286ZM18.082,7.833L18.932,7.834V7.833H18.082ZM14.534,11.38V12.23H14.534L14.534,11.38ZM10.986,7.833H10.136L10.136,7.834L10.986,7.833ZM14.53,13.829L14.53,14.679C17.542,14.679 19.96,16.198 20.811,18.117L21.588,17.772L22.365,17.427C21.178,14.753 18.046,12.979 14.53,12.979L14.53,13.829ZM21.588,17.772L20.811,18.117C20.89,18.294 20.947,18.424 20.991,18.537C21.034,18.649 21.051,18.712 21.057,18.747C21.061,18.775 21.057,18.772 21.061,18.757C21.063,18.743 21.065,18.753 21.037,18.796L21.75,19.259L22.463,19.723C22.724,19.32 22.809,18.904 22.732,18.459C22.671,18.102 22.501,17.734 22.365,17.427L21.588,17.772ZM21.75,19.259L21.038,18.796C21.025,18.815 21.025,18.809 21.037,18.802C21.044,18.797 21.029,18.81 20.959,18.824C20.785,18.859 20.524,18.863 20.005,18.863V19.713V20.563C20.452,20.563 20.916,20.567 21.299,20.49C21.752,20.397 22.166,20.178 22.462,19.723L21.75,19.259ZM20.005,19.713V18.863H9.056V19.713V20.563H20.005V19.713ZM9.056,19.713V18.863C8.536,18.863 8.275,18.86 8.1,18.824C8.031,18.81 8.015,18.797 8.022,18.802C8.034,18.809 8.035,18.815 8.022,18.796L7.31,19.259L6.597,19.723C6.893,20.178 7.308,20.397 7.762,20.49C8.144,20.568 8.609,20.563 9.056,20.563V19.713ZM7.31,19.259L8.022,18.796C7.994,18.753 7.996,18.743 7.999,18.757C8.002,18.772 7.998,18.775 8.003,18.747C8.009,18.712 8.026,18.649 8.069,18.537C8.113,18.424 8.17,18.294 8.249,18.117L7.472,17.772L6.695,17.427C6.559,17.734 6.389,18.102 6.328,18.459C6.251,18.904 6.335,19.32 6.597,19.723L7.31,19.259ZM7.472,17.772L8.249,18.117C9.1,16.198 11.518,14.679 14.53,14.679V13.829V12.979C11.015,12.979 7.881,14.753 6.695,17.427L7.472,17.772ZM14.534,4.286L14.534,5.136C16.024,5.136 17.232,6.344 17.232,7.833H18.082H18.932C18.932,5.405 16.963,3.436 14.534,3.436L14.534,4.286ZM18.082,7.833L17.232,7.833C17.232,9.323 16.024,10.53 14.534,10.53L14.534,11.38L14.534,12.23C16.962,12.23 18.932,10.262 18.932,7.834L18.082,7.833ZM14.534,11.38V10.53C13.044,10.53 11.836,9.323 11.836,7.833L10.986,7.833L10.136,7.834C10.137,10.262 12.106,12.23 14.534,12.23V11.38ZM10.986,7.833H11.836C11.836,6.344 13.044,5.136 14.534,5.136V4.286V3.436C12.106,3.436 10.136,5.405 10.136,7.833H10.986Z"/>'),
  grid: icon(24, '<path d="M14.8,21H19.2C20.194,21 21,20.194 21,19.2V14.8C21,13.806 20.194,13 19.2,13H14.8C13.806,13 13,13.806 13,14.8V19.2C13,20.194 13.806,21 14.8,21Z"/><path d="M4.8,21H9.2C10.194,21 11,20.194 11,19.2V14.8C11,13.806 10.194,13 9.2,13H4.8C3.806,13 3,13.806 3,14.8L3,19.2C3,20.194 3.806,21 4.8,21Z"/><path d="M14.8,11H20.2C21.194,11 22,10.194 22,9.2V3.8C22,2.806 21.194,2 20.2,2H14.8C13.806,2 13,2.806 13,3.8V9.2C13,10.194 13.806,11 14.8,11Z"/><path d="M4.8,11H9.2C10.194,11 11,10.194 11,9.2V4.8C11,3.806 10.194,3 9.2,3H4.8C3.806,3 3,3.806 3,4.8L3,9.2C3,10.194 3.806,11 4.8,11Z"/>'),
  book: icon(24, '<path d="M2.003,7.9C2.003,7.473 2.379,7.149 2.802,7.206C4.041,7.371 5.463,7.649 7.003,8.111C8.757,8.638 10.248,9.28 11.453,9.891V22.891C10.248,22.28 8.757,21.638 7.003,21.111C5.386,20.625 3.9,20.344 2.618,20.182C2.266,20.137 2.003,19.843 2.003,19.488V7.9ZM21.997,7.9V19.488C21.997,19.843 21.734,20.137 21.382,20.182C20.1,20.344 18.614,20.625 16.997,21.111C15.243,21.638 13.752,22.28 12.547,22.891V9.891C13.752,9.28 15.243,8.638 16.997,8.111C18.537,7.649 19.959,7.371 21.198,7.206C21.621,7.149 21.997,7.473 21.997,7.9ZM20.341,14.647C20.29,14.346 19.997,14.141 19.707,14.198C18.726,14.366 17.736,14.6 16.766,14.893C16.158,15.073 15.515,15.294 14.803,15.57C14.52,15.679 14.38,15.998 14.49,16.282C14.574,16.5 14.782,16.632 15.002,16.632C15.069,16.632 15.136,16.621 15.202,16.595C15.884,16.331 16.498,16.119 17.081,15.947C18.011,15.667 18.957,15.443 19.892,15.282C20.192,15.23 20.393,14.946 20.341,14.647ZM20.341,11.308C20.29,11.008 19.997,10.802 19.707,10.859C18.726,11.027 17.736,11.262 16.765,11.554C16.148,11.738 15.506,11.959 14.803,12.231C14.52,12.341 14.38,12.659 14.49,12.943C14.574,13.161 14.782,13.294 15.002,13.294C15.069,13.294 15.136,13.282 15.202,13.257C15.875,12.996 16.489,12.784 17.081,12.608C18.011,12.328 18.957,12.104 19.892,11.943C20.192,11.891 20.393,11.607 20.341,11.308Z"/><path d="M14.146,1.109H10.03C8.405,1.109 6.949,2.326 6.864,3.948C6.774,5.678 8.15,7.109 9.86,7.109H10.359L11.616,8.639C11.816,8.883 12.189,8.883 12.389,8.639L13.647,7.109H13.976C15.6,7.109 17.056,5.893 17.141,4.271C17.232,2.541 15.856,1.109 14.146,1.109Z"/>'),
  search: icon(20, '<path d="M2.822,8.191C2.822,5.226 5.226,2.822 8.191,2.822C11.156,2.822 13.56,5.226 13.56,8.191C13.56,11.156 11.156,13.56 8.191,13.56C5.226,13.56 2.822,11.156 2.822,8.191ZM8.191,1.422C4.452,1.422 1.422,4.452 1.422,8.191C1.422,11.929 4.452,14.96 8.191,14.96C9.735,14.96 11.159,14.442 12.298,13.571L17.075,18.348C17.426,18.699 17.996,18.699 18.347,18.348C18.699,17.997 18.699,17.427 18.347,17.075L13.571,12.299C14.442,11.16 14.96,9.736 14.96,8.191C14.96,4.452 11.929,1.422 8.191,1.422Z" fill-rule="evenodd"/>'),
  send: icon(24, '<path d="M12.273,6.57C11.999,6.57 11.735,6.684 11.546,6.884L7.88,10.764C7.501,11.165 7.519,11.797 7.92,12.177C8.321,12.556 8.954,12.538 9.333,12.137L11.273,10.083V16.37C11.273,16.922 11.721,17.37 12.273,17.37C12.826,17.37 13.273,16.922 13.273,16.37V10.084L15.213,12.137C15.592,12.538 16.226,12.556 16.627,12.177C17.028,11.797 17.046,11.165 16.667,10.764L13,6.884C12.811,6.684 12.548,6.57 12.273,6.57Z"/>'),
  trash: icon(24, '<path d="M13.3037,1.55176C14.2059,1.55185 15.0075,2.12949 15.293,2.98535L15.8516,4.66211H21.2529C21.6392,4.66241 21.9529,4.97605 21.9531,5.3623C21.9529,5.74849 21.6391,6.0622 21.2529,6.0625H19.8213L19.7832,6.68262L19.0791,18.1865C19.041,18.8095 19.0103,19.3182 18.9521,19.7295C18.8927,20.1492 18.7979,20.5253 18.6016,20.873C18.2925,21.4203 17.8238,21.8606 17.2588,22.1357C16.8998,22.3105 16.5182,22.3824 16.0957,22.416C15.6817,22.4489 15.172,22.4482 14.5479,22.4482H9.4541C8.83005,22.4482 8.3203,22.4489 7.90625,22.416C7.48381,22.3824 7.10214,22.3103 6.74316,22.1357C6.17815,21.8608 5.70954,21.4201 5.40039,20.873C5.20407,20.5254 5.10922,20.1491 5.0498,19.7295C4.99162,19.3183 4.96099,18.8095 4.92285,18.1865L4.21875,6.68262L4.18066,6.0625H2.74707C2.36063,6.0625 2.04714,5.74868 2.04688,5.3623C2.04706,4.97586 2.36058,4.66211 2.74707,4.66211H8.47168L9.03027,2.98535C9.31583,2.1295 10.1173,1.55177 11.0195,1.55176H13.3037ZM5.61523,6.59668L6.32031,18.1006C6.35982,18.7459 6.38698,19.1898 6.43555,19.5332C6.48294,19.8678 6.54376,20.051 6.61914,20.1846C6.78863,20.4844 7.04584,20.7262 7.35547,20.877C7.49334,20.9439 7.68007,20.9937 8.0166,21.0205C8.36236,21.048 8.80757,21.0488 9.4541,21.0488H14.5479C15.1944,21.0488 15.6396,21.048 15.9854,21.0205C16.3221,20.9936 16.5086,20.944 16.6465,20.877C16.9561,20.7261 17.2134,20.4845 17.3828,20.1846C17.4582,20.051 17.519,19.8679 17.5664,19.5332C17.615,19.1898 17.6421,18.7459 17.6816,18.1006L18.3857,6.59668L18.4189,6.0625H5.58301L5.61523,6.59668ZM12.0029,9.20996C12.3892,9.21021 12.703,9.52381 12.7031,9.91016V17.6445C12.7029,18.0307 12.3891,18.3445 12.0029,18.3447C11.6166,18.3446 11.303,18.0308 11.3027,17.6445V9.91016C11.3028,9.52372 11.6165,9.21006 12.0029,9.20996ZM8.73535,9.21094C9.12159,9.19853 9.4444,9.50147 9.45703,9.8877L9.70801,17.6221C9.72013,18.0081 9.41726,18.3311 9.03125,18.3438C8.64528,18.3559 8.32131,18.053 8.30859,17.667L8.05859,9.93262C8.04632,9.54663 8.34941,9.2238 8.73535,9.21094ZM15.2686,9.21094C15.6545,9.22377 15.9576,9.54661 15.9453,9.93262L15.6943,17.667C15.6816,18.053 15.3587,18.356 14.9727,18.3438C14.5866,18.3312 14.2838,18.0081 14.2959,17.6221L14.5459,9.8877C14.5585,9.50146 14.8823,9.19852 15.2686,9.21094ZM11.0195,2.95215C10.7198,2.95216 10.4533,3.14443 10.3584,3.42871L9.94727,4.66211H14.376L13.9648,3.42871C13.87,3.14441 13.6034,2.95224 13.3037,2.95215H11.0195Z"/>'),
  more: icon(24, '<path d="M12,13.75C12.967,13.75 13.75,12.966 13.75,12C13.75,11.033 12.967,10.25 12,10.25C11.033,10.25 10.25,11.033 10.25,12C10.25,12.966 11.033,13.75 12,13.75Z"/><path d="M12,6.625C12.967,6.625 13.75,5.842 13.75,4.875C13.75,3.908 12.967,3.125 12,3.125C11.033,3.125 10.25,3.908 10.25,4.875C10.25,5.842 11.033,6.625 12,6.625Z"/><path d="M12,20.875C12.967,20.875 13.75,20.091 13.75,19.125C13.75,18.158 12.967,17.375 12,17.375C11.033,17.375 10.25,18.158 10.25,19.125C10.25,20.091 11.033,20.875 12,20.875Z"/>'),
  ai: icon(24, '<path d="M12.2683 8.98737C12.3726 8.95348 12.4853 8.95357 12.5896 8.98737C12.7083 9.02593 12.8116 9.12923 13.0174 9.33502L14.743 11.0606C14.9488 11.2664 15.052 11.3697 15.0906 11.4883C15.1245 11.5927 15.1245 11.7052 15.0906 11.8096C15.052 11.9284 14.9489 12.0314 14.743 12.2374L5.57304 21.4083C4.77185 22.2091 3.47299 22.2089 2.67167 21.4083C1.8704 20.607 1.86964 19.3073 2.67069 18.5059L11.8406 9.33502C12.0465 9.12917 12.1497 9.02598 12.2683 8.98737ZM15.8514 18.0831C15.8847 18.0432 15.9459 18.0432 15.9793 18.0831C15.9894 18.0952 15.9993 18.1236 16.0183 18.1807C16.1148 18.4695 16.1629 18.6145 16.2273 18.7442C16.4298 19.1517 16.7602 19.4822 17.1678 19.6846C17.2974 19.749 17.4418 19.7972 17.7303 19.8936C17.7875 19.9128 17.8168 19.9226 17.8289 19.9327C17.8684 19.9661 17.8687 20.0273 17.8289 20.0606C17.8168 20.0707 17.7875 20.0796 17.7303 20.0987C17.4416 20.1951 17.2975 20.2442 17.1678 20.3087C16.7603 20.5111 16.4298 20.8407 16.2273 21.2481C16.1629 21.3778 16.1148 21.5228 16.0183 21.8116C15.9993 21.8687 15.9894 21.8971 15.9793 21.9092C15.9459 21.9492 15.8847 21.9492 15.8514 21.9092C15.8413 21.897 15.8313 21.8686 15.8123 21.8116C15.7158 21.5228 15.6678 21.3778 15.6033 21.2481C15.4008 20.8407 15.0703 20.5111 14.6629 20.3087C14.5332 20.2442 14.3891 20.1952 14.1004 20.0987C14.0431 20.0796 14.0139 20.0707 14.0017 20.0606C13.9621 20.0274 13.9624 19.9661 14.0017 19.9327C14.0139 19.9226 14.0431 19.9128 14.1004 19.8936C14.3888 19.7972 14.5333 19.749 14.6629 19.6846C15.0704 19.4822 15.4008 19.1517 15.6033 18.7442C15.6678 18.6145 15.7158 18.4695 15.8123 18.1807C15.8314 18.1237 15.8413 18.0952 15.8514 18.0831ZM20.3914 12.8555C20.4364 12.8017 20.5193 12.8018 20.5642 12.8555C20.5779 12.8718 20.5912 12.9103 20.617 12.9874C20.747 13.3764 20.8114 13.5714 20.8982 13.7462C21.1711 14.2955 21.6165 14.7408 22.1658 15.0137C22.3406 15.1006 22.5355 15.166 22.9246 15.296C23.0014 15.3216 23.0401 15.3341 23.0564 15.3477C23.1102 15.3927 23.1102 15.4756 23.0564 15.5206C23.0401 15.5342 23.0015 15.5466 22.9246 15.5723C22.5355 15.7023 22.3406 15.7677 22.1658 15.8546C21.6165 16.1275 21.1711 16.5728 20.8982 17.1221C20.8114 17.2969 20.747 17.4919 20.617 17.8809C20.5912 17.958 20.5779 17.9964 20.5642 18.0128C20.5193 18.0665 20.4364 18.0665 20.3914 18.0128C20.3778 17.9964 20.3653 17.9577 20.3396 17.8809C20.2096 17.4918 20.1442 17.2969 20.0574 17.1221C19.7845 16.5728 19.3392 16.1275 18.7898 15.8546C18.6151 15.7678 18.4201 15.7023 18.031 15.5723C17.9542 15.5466 17.9155 15.5342 17.8992 15.5206C17.8454 15.4756 17.8454 15.3927 17.8992 15.3477C17.9155 15.3341 17.9542 15.3216 18.031 15.296C18.4201 15.166 18.6151 15.1005 18.7898 15.0137C19.3392 14.7408 19.7845 14.2955 20.0574 13.7462C20.1442 13.5714 20.2097 13.3764 20.3396 12.9874C20.3653 12.9105 20.3778 12.8718 20.3914 12.8555ZM16.1453 5.03033C16.9466 4.229 18.2472 4.22908 19.0486 5.03033C19.8498 5.83173 19.8489 7.13139 19.0476 7.93268L16.9832 9.99713C16.7773 10.2031 16.6742 10.3062 16.5555 10.3448C16.4511 10.3787 16.3385 10.3787 16.2342 10.3448C16.1155 10.3062 16.0122 10.2029 15.8064 9.99713L14.0808 8.27155C13.8751 8.06576 13.7718 7.9625 13.7332 7.84381C13.6994 7.73949 13.6993 7.62682 13.7332 7.52252C13.7718 7.40384 13.875 7.30065 14.0808 7.09479L16.1453 5.03033ZM5.88163 2.36139C5.93911 2.29262 6.04485 2.29262 6.10233 2.36139C6.11975 2.3823 6.13679 2.43177 6.16972 2.53033C6.33586 3.02761 6.41906 3.2766 6.53007 3.50006C6.87898 4.20225 7.44796 4.77132 8.15019 5.12018C8.37367 5.23119 8.62247 5.31433 9.11991 5.48053C9.21824 5.51338 9.26786 5.52956 9.28886 5.54694C9.3576 5.6044 9.35754 5.71014 9.28886 5.76764C9.26799 5.78508 9.2186 5.80205 9.11991 5.83502C8.62246 6.00123 8.37369 6.08434 8.15019 6.19537C7.44789 6.54428 6.87896 7.11319 6.53007 7.81549C6.41904 8.03899 6.33593 8.28775 6.16972 8.78522C6.13674 8.88391 6.11978 8.9333 6.10233 8.95416C6.04483 9.02281 5.93908 9.02289 5.88163 8.95416C5.86426 8.93317 5.84808 8.88355 5.81523 8.78522C5.64902 8.28777 5.56589 8.03898 5.45487 7.81549C5.10601 7.11326 4.53695 6.54428 3.83476 6.19537C3.61129 6.08436 3.36232 6.00117 2.86503 5.83502C2.76646 5.80209 2.71699 5.78506 2.69608 5.76764C2.62732 5.71016 2.62732 5.60442 2.69608 5.54694C2.71717 5.52961 2.76695 5.5133 2.86503 5.48053C3.36239 5.31436 3.61128 5.2312 3.83476 5.12018C4.53696 4.7713 5.10598 4.20226 5.45487 3.50006C5.56589 3.27659 5.64906 3.02767 5.81523 2.53033C5.84798 2.43231 5.86432 2.3825 5.88163 2.36139Z"/>'),
  /* Kit aliases: rename = pen, fork/copy = the two stacked cards
     (coui_flip_phone_filled reads as a copy glyph at 15px), resume = next
     arrow. */
  edit: icon(24, '<path d="M18.3009,9.8353L8.5370,19.6000C8.3706,19.7664 8.1684,19.8931 7.9459,19.9708L3.2859,21.5988C2.7325,21.7921 2.2009,21.2605 2.3942,20.7071L4.0222,16.0471L4.0222,16.0470C4.1004,15.8232 4.2281,15.6201 4.3940,15.4560L14.1565,5.6936C16.6646,5.9832 18.0105,7.3280 18.3009,9.8353ZM20.5480,3.4420C21.7858,4.6798 21.9832,6.1545 21.0750,7.0610L19.4964,8.6397C18.9569,6.4347 17.5579,5.0365 15.3523,4.4978L16.9316,2.9185C17.8383,2.0100 19.3119,2.2059 20.5480,3.4420Z"/>'),
  copy: icon(24, '<path d="M15.4,3H3.6C2.716,3 2,3.716 2,4.6V19.4C2,20.284 2.716,21 3.6,21H15.4C16.284,21 17,20.284 17,19.4V4.6C17,3.716 16.284,3 15.4,3ZM15.5,18.8C15.5,19.185 15.185,19.5 14.8,19.5H4.2C3.815,19.5 3.5,19.185 3.5,18.8V5.2C3.5,4.815 3.815,4.5 4.2,4.5H15.4C15.455,4.5 15.5,4.545 15.5,4.6V18.8Z"/><path d="M14.4,18.4V5.6L4.6,5.6V18.4H14.4Z"/><path d="M22.18,17H10.055C9.415,17 8.837,16.619 8.584,16.03L3.268,3.626C3.141,3.33 3.359,3 3.681,3H16.945C17.585,3 18.163,3.381 18.416,3.97L23.283,15.327C23.622,16.119 23.042,17 22.18,17Z"/>'),
  play: icon(24, '<path d="M5,6L10.646,11.646C10.842,11.842 10.842,12.158 10.646,12.354L5,18" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>'),
  check: icon(24, '<path d="M9,12.435L13.388,17L23,7" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>'),
  stop: icon(24, '<rect x="7.5" y="7.5" width="9" height="9" rx="2.2"/>'),
  pause: icon(24, '<rect x="6.5" y="5.5" width="3.8" height="13" rx="1.6"/><rect x="13.7" y="5.5" width="3.8" height="13" rx="1.6"/>'),
  folder: icon(24, '<path d="M3,6.6C3,5.164 4.164,4 5.6,4H9.414C9.944,4 10.453,4.211 10.828,4.586L12.243,6H18.4C19.836,6 21,7.164 21,8.6V17.4C21,18.836 19.836,20 18.4,20H5.6C4.164,20 3,18.836 3,17.4V6.6Z"/>'),
  chevron: icon(24, '<path d="M9,6L15,12L9,18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>'),
};

const SLASH_COMMANDS = [
  { cmd: '/new', desc: 'Start a fresh session', run: () => newSession() },
  { cmd: '/fork', desc: 'Clone conversation into a new independent session', run: () => forkCloneSession(null) },
  { cmd: '/revert', desc: 'Undo last turn and restore workspace files', run: () => revertToTurn({ steps: 1 }) },
  { cmd: '/unrevert', desc: 'Restore the most recent /revert', run: () => unrevertLast() },
  { cmd: '/rename', desc: 'Rename the active session: /rename <title>', fill: '/rename ' },
  { cmd: '/route', desc: 'Choose a strategy for one message', fill: '/route ' },
  { cmd: '/orch', desc: 'Dual-model orchestrator: /orch on|off|planner|executor|<goal>', fill: '/orch ' },
  { cmd: '/swarm', desc: 'Launch parallel worktree swarm: /swarm <goal>', fill: '/swarm ' },
  { cmd: '/swarm-audit', desc: 'Security Hunt → Refute → Verify swarm', fill: '/swarm-audit ' },
  { cmd: '/agent', desc: 'Switch primary agent: /agent <name>', fill: '/agent ' },
  { cmd: '/plan', desc: 'Investigate read-only, then propose a plan', fill: '/plan ' },
  { cmd: '/execute', desc: 'Approve the plan and switch to execute mode', run: () => setMode('execute') },
  { cmd: '/model', desc: 'Set the active model and optional reasoning effort', fill: '/model ' },
  { cmd: '/models', desc: 'Open the live model catalog', run: () => openModelPicker(true) },
  { cmd: '/compact', desc: 'Fold the oldest half of the conversation', run: () => compactOldest() },
  { cmd: '/refine-prompt', desc: 'Open Prompt Optimize & telemetry', run: () => showOptimize() },
  { cmd: '/clear', desc: 'Clear current conversation branch', run: () => clearSession() },
];

const KIND_BADGE = {
  'task.added': '',
  'worker.spawned': 'run',
  'worker.killed': 'err',
  'verify.failed': 'err',
  'verify.merged': 'ok',
};

function loadCollapsedProjects() {
  try {
    const raw = JSON.parse(localStorage.getItem('myriad-collapsed-projects') || '[]');
    return new Set(Array.isArray(raw) ? raw : []);
  } catch {
    return new Set();
  }
}

function saveCollapsedProjects() {
  try {
    localStorage.setItem('myriad-collapsed-projects', JSON.stringify([...state.collapsedProjects]));
  } catch {}
}

const state = {
  status: null,
  orchPending: false,
  lastUsage: null,
  models: [],
  modelsError: null,
  modelsRefetchScheduled: false,
  attachments: [],
  modelFilter: '',
  pickerTarget: 'active',
  swarm: { connected: false, source: 'daemon', socket: '', error: null, tasks: [], counts: {}, ready: [], events: [], cursor: 0 },
  workerLogs: {},
  selectedWorker: null,
  workerDiff: '',
  workerDiffError: null,
  sessions: {
    configured: false,
    session_id: null,
    title: '',
    cursor: null,
    nodes: [],
    branches: [],
    sessions: [],
    standalone_sessions: [],
    projects: [],
    active_workspace: null,
    active_project_id: null,
    active_project_name: null,
    transcript: [],
  },
  collapsedProjects: loadCollapsedProjects(),
  projectBrowser: {
    path: '',
    parent: null,
    home: '',
    entries: [],
    total: 0,
    truncated: false,
    filter: '',
    selectedIdx: 0,
    arrowPicked: false,
    reqId: 0,
    debounceTimer: null,
    loading: false,
    error: null,
  },
  hydratedSessionId: null,
  optimize: null,
  subagents: [],
  selectedSubagent: null,
  subagentDetail: null,
  subagentLoading: false,
  sessionDiff: null,
  sessionDiffError: null,
  sessionDiffEpoch: 0,
  tab: 'swarm',
  busy: false,
  activeTurn: null,
  remoteTurn: null,
  children: new Map(),
  daemonSeq: -1,
  abortController: null,
  turnEpoch: 0,
  cancelFallback: 0,
  paneKey: '',
  slashIndex: 0,
  slashMatches: [],
  eventSource: null,
  lastEventSeq: 0,
};

const HERO_CHIPS = [
  ['Explain what this project does, where it starts, and how its main parts fit together.', 'Explain this project'],
  ['Review my current changes for bugs and missing tests. Report findings without editing files.', 'Review my changes'],
  ['Trace the cause of this problem and suggest a fix. Here is what happened: ', 'Debug a problem'],
];

/** Fresh empty-state hero (chips re-wired on every rebuild). */
function buildHero() {
  const offline = h('div', { class: 'hero-offline', id: 'hero-offline' }, [
    h('span', { text: 'No provider is configured yet.' }),
    h('button', {
      class: 'btn small',
      type: 'button',
      text: 'Add a key in the Vault',
      onclick: () => openVaultModal(true),
    }),
  ]);
  return h('div', { class: 'hero', id: 'hero' }, [
    h('div', { class: 'hero-mark', html: ICON.grid }),
    h('h1', { text: 'What should we work on?' }),
    h('p', {
      text: 'Start with a task or choose an example to edit.',
    }),
    h('div', { class: 'chips' }, HERO_CHIPS.map(([prompt, label]) =>
      h('button', {
        class: 'chip',
        type: 'button',
        text: label,
        title: prompt,
        onclick: () => {
          if (input.value) return;
          input.value = prompt;
          autosize();
          input.focus();
        },
      }),
    )),
    offline,
  ]);
}

function showHero() {
  $('#transcript').replaceChildren(buildHero());
  const offline = $('#hero-offline');
  if (offline) offline.hidden = Boolean(state.status?.configured);
  updateComposer();
  scrollToBottom();
}

// ---------------------------------------------------------------- utilities

function formatBytes(bytes) {
  if (!bytes) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

/**
 * Canonical cache hit rate, identical to the kernel's
 * `Usage::cache_hit_rate()`: hits over `max(input_tokens, hits)`, and only
 * when the provider reported any cache activity. Returns null otherwise.
 */
function cacheHitRate(usage) {
  if (!usage) return null;
  const hit = Number(usage.cache_read_tokens || 0);
  const write = Number(usage.cache_write_tokens || 0);
  if (hit === 0 && write === 0) return null;
  const total = Math.max(Number(usage.input_tokens || 0), hit);
  return total > 0 ? hit / total : null;
}

function formatCount(value) {
  const number = Number(value ?? 0);
  if (number < 1000) return String(number);
  if (number < 1_000_000) return `${(number / 1000).toFixed(number < 10_000 ? 1 : 0)}k`;
  return `${(number / 1_000_000).toFixed(1)}M`;
}

function formatAge(ms) {
  if (!ms) return '';
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 60) return 'now';
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

function formatArguments(value) {
  if (value === null || value === undefined) return '';
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

function shortModel(label) {
  if (!label || label === '-') return 'Select';
  return label.length > 22 ? `${label.slice(0, 21)}…` : label;
}

function toast(message, kind = 'info') {
  const node = h('div', {
    class: `toast ${kind}`,
    text: message,
    role: kind === 'error' ? 'alert' : null,
    onclick: () => node.remove(),
  });
  $('#toasts').append(node);
  setTimeout(() => node.classList.add('out'), 4200);
  setTimeout(() => node.remove(), 4500);
}

function reportError(error) {
  const message = error?.message || String(error);
  if (error?.status === 409) return;
  toast(message, 'error');
}

// ------------------------------------------------------------ theme & modals

const THEME_KEY = 'myriad-theme';

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  const btn = $('#btn-theme');
  if (btn) {
    btn.innerHTML = ICON.theme;
    btn.title = theme === 'light' ? 'Switch to dark theme' : 'Switch to light theme';
  }
  for (const pick of $$('[data-theme-pick]')) {
    const on = pick.dataset.themePick === theme;
    pick.classList.toggle('active', on);
    pick.setAttribute('aria-pressed', String(on));
  }
}

function setTheme(theme) {
  if (theme !== 'light' && theme !== 'dark') return;
  try {
    localStorage.setItem(THEME_KEY, theme);
  } catch {}
  applyTheme(theme);
}

function initTheme() {
  let saved = null;
  try {
    saved = localStorage.getItem(THEME_KEY);
  } catch {}
  const initial =
    saved === 'light' || saved === 'dark'
      ? saved
      : window.matchMedia('(prefers-color-scheme: light)').matches
        ? 'light'
        : 'dark';
  applyTheme(initial);
}

function toggleTheme() {
  const next = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
  setTheme(next);
}

// A dialog owns the focus while it is up. `inert` on the shell both keeps Tab
// inside the dialog and hides the background from assistive tech, which is what
// aria-modal promises; the opener gets focus back on close.
let modalReturnFocus = null;

function syncModalInert() {
  const anyOpen = !$('#vault-modal').hidden || !$('#optimize-modal').hidden;
  app.inert = anyOpen;
  if (anyOpen) return;
  const target = modalReturnFocus;
  modalReturnFocus = null;
  if (target && document.contains(target)) target.focus();
}

function openModal(modal, focusSelector) {
  if (!modal || !modal.hidden) return;
  if (!modalReturnFocus) modalReturnFocus = document.activeElement;
  modal.hidden = false;
  app.inert = true;
  const target = focusSelector && $(focusSelector, modal);
  if (target) setTimeout(() => target.focus(), 20);
}

function closeModal(modal) {
  if (!modal || modal.hidden) return;
  modal.hidden = true;
  syncModalInert();
}

const VAULT_PROVIDERS = ['opencode-go', 'deepseek', 'anthropic', 'openai', 'openrouter'];

function setVaultProvider(value) {
  const inputEl = $('#vault-provider');
  const labelEl = $('#vault-provider-current');
  if (inputEl) inputEl.value = value;
  if (labelEl) labelEl.textContent = value;
  renderVaultProviderMenu();
}

function renderVaultProviderMenu() {
  const list = $('#vault-provider-list');
  if (!list) return;
  const active = $('#vault-provider')?.value || VAULT_PROVIDERS[0];
  list.replaceChildren(
    ...VAULT_PROVIDERS.map((provider) => {
      const current = provider === active;
      return h(
        'button',
        {
          type: 'button',
          class: `menu-row${current ? ' current' : ''}`,
          role: 'option',
          'aria-selected': String(current),
          onclick: () => {
            setVaultProvider(provider);
            closeVaultProviderPicker();
            $('#btn-vault-provider')?.focus();
          },
        },
        [
          h('span', { class: 'menu-label', text: provider }),
          h('i', { class: 'menu-check', html: current ? ICON.check : '' }),
        ],
      );
    }),
  );
}

function openVaultProviderPicker() {
  const pop = $('#vault-provider-pop');
  if (!pop) return;
  const open = pop.hidden;
  pop.hidden = !open;
  $('#btn-vault-provider')?.setAttribute('aria-expanded', String(open));
  if (open) {
    renderVaultProviderMenu();
    $('#vault-provider-list .current')?.scrollIntoView({ block: 'nearest' });
  }
}

function closeVaultProviderPicker() {
  const pop = $('#vault-provider-pop');
  if (pop) pop.hidden = true;
  $('#btn-vault-provider')?.setAttribute('aria-expanded', 'false');
}

function openSettingsTab(tab = 'keys') {
  for (const button of $$('.settings-nav button')) {
    const on = button.dataset.settingsTab === tab;
    button.classList.toggle('active', on);
    button.setAttribute('aria-selected', String(on));
    button.tabIndex = on ? 0 : -1;
  }
  for (const pane of $$('.settings-pane')) {
    pane.hidden = pane.dataset.settingsPane !== tab;
  }
}

function renderSettingsSummary() {
  const status = state.status;
  const wsEl = $('#settings-ws-val');
  const daemonEl = $('#settings-daemon-val');
  const keysEl = $('#settings-keys-val');
  const boundWs = status?.session_workspace ?? state.sessions?.active_workspace ?? null;
  if (wsEl) wsEl.textContent = boundWs || 'Standalone (no workspace)';
  if (daemonEl) daemonEl.textContent = status?.daemon?.connected ? 'myriadd online' : 'in-process';
  if (keysEl) keysEl.textContent = String(status?.vault_providers?.length ?? 0);
}

function openVaultModal(focusKey = false) {
  closeVaultProviderPicker();
  if (focusKey) openSettingsTab('keys');
  openModal($('#vault-modal'), focusKey ? '#vault-key' : '.modal-head .icon-btn');
  renderVault();
  renderSettingsSummary();
}

function closeVaultModal() {
  closeVaultProviderPicker();
  closeModal($('#vault-modal'));
}

function openOptimizeModal() {
  openModal($('#optimize-modal'), '.modal-head .icon-btn');
  refreshOptimize();
}

function closeOptimizeModal() {
  closeModal($('#optimize-modal'));
}

function openProjectModal() {
  const nameInput = $('#project-name-input');
  if (nameInput) nameInput.value = '';
  const initialPath = state.status?.session_workspace || state.sessions?.active_workspace || '';
  openModal($('#project-modal'), '#project-path-input');
  void browseDirs(initialPath);
}

function closeProjectModal() {
  clearTimeout(state.projectBrowser.debounceTimer);
  state.projectBrowser.debounceTimer = null;
  closeModal($('#project-modal'));
}

function parseProjectPathInput(rawValue, currentPath, homePath) {
  const raw = (rawValue || '').trim();
  if (!raw) return { dir: currentPath || '', filter: '' };
  if (raw === '~') return { dir: '~', filter: '' };
  if (raw.endsWith('/')) {
    const trimmed = raw === '/' ? '/' : raw.replace(/\/+$/, '') || '/';
    return { dir: trimmed, filter: '' };
  }
  if (raw.includes('/')) {
    const slash = raw.lastIndexOf('/');
    const base = raw.slice(0, slash) || '/';
    const tail = raw.slice(slash + 1);
    const normCurrent = (currentPath || '').replace(/\/+$/, '');
    const normRaw = raw.replace(/\/+$/, '');
    if (normCurrent && normRaw === normCurrent) {
      return { dir: currentPath, filter: '' };
    }
    if (homePath && raw === '~') return { dir: '~', filter: '' };
    return { dir: base, filter: tail };
  }
  return { dir: currentPath || '', filter: raw };
}

function isSameDir(targetDir, loadedPath, homePath) {
  if (!loadedPath) return false;
  let normTarget = (targetDir || '').trim();
  if (normTarget === '~' && homePath) normTarget = homePath;
  else if (normTarget.startsWith('~/') && homePath) normTarget = `${homePath}/${normTarget.slice(2)}`;
  if (normTarget.length > 1) normTarget = normTarget.replace(/\/+$/, '');
  const normLoaded = loadedPath.length > 1 ? loadedPath.replace(/\/+$/, '') : loadedPath;
  return normTarget === normLoaded;
}

function filteredProjectDirs() {
  const entries = state.projectBrowser.entries || [];
  const q = (state.projectBrowser.filter || '').trim().toLowerCase();
  if (!q) return entries;
  const ranked = [];
  for (const entry of entries) {
    const lower = entry.name.toLowerCase();
    if (!lower.includes(q)) continue;
    const rank = lower === q ? 0 : lower.startsWith(q) ? 1 : 2;
    ranked.push({ entry, rank, dot: entry.name.startsWith('.') ? 1 : 0, lower });
  }
  ranked.sort((a, b) => a.rank - b.rank || a.dot - b.dot || a.lower.localeCompare(b.lower));
  return ranked.map((item) => item.entry);
}

function renderHighlightedDirName(name, query) {
  const q = (query || '').trim();
  if (!q) return [document.createTextNode(name)];
  const idx = name.toLowerCase().indexOf(q.toLowerCase());
  if (idx === -1) return [document.createTextNode(name)];
  const nodes = [];
  if (idx > 0) nodes.push(document.createTextNode(name.slice(0, idx)));
  nodes.push(h('mark', { text: name.slice(idx, idx + q.length) }));
  if (idx + q.length < name.length) nodes.push(document.createTextNode(name.slice(idx + q.length)));
  return nodes;
}

async function browseDirs(path = '', opts = {}) {
  const { syncInput = true, trailingSlash = false, filter = '', serverQuery = '' } = opts;
  const list = $('#project-dir-list');
  const pathInput = $('#project-path-input');
  const upBtn = $('#btn-project-up');
  const reqId = ++state.projectBrowser.reqId;
  state.projectBrowser.loading = true;
  state.projectBrowser.error = null;
  state.projectBrowser.filter = filter;
  state.projectBrowser.selectedIdx = 0;
  state.projectBrowser.arrowPicked = false;
  if (syncInput && list) {
    list.replaceChildren(h('div', { class: 'rail-empty', text: 'Loading directories…' }));
  }
  try {
    const res = await api.fsDirs(path, serverQuery);
    if (reqId !== state.projectBrowser.reqId) return;
    state.projectBrowser = {
      ...state.projectBrowser,
      path: res.path || '',
      parent: res.parent || null,
      home: res.home || state.projectBrowser.home || '',
      entries: res.entries || [],
      total: Number(res.total ?? (res.entries || []).length),
      truncated: Boolean(res.truncated),
      loading: false,
      error: null,
    };
    if (syncInput && pathInput && res.path) {
      pathInput.value = trailingSlash && res.path !== '/' ? `${res.path}/` : res.path;
    }
    if (upBtn) upBtn.disabled = !res.parent;
    renderProjectDirList();
    if (!serverQuery && res.truncated && state.projectBrowser.filter) {
      void browseDirs(res.path, {
        syncInput: false,
        filter: state.projectBrowser.filter,
        serverQuery: state.projectBrowser.filter,
      });
    }
  } catch (error) {
    if (reqId !== state.projectBrowser.reqId) return;
    state.projectBrowser.loading = false;
    state.projectBrowser.error = error.message;
    if (upBtn) upBtn.disabled = !state.projectBrowser.parent;
    const countEl = $('#project-dir-count');
    if (countEl) countEl.textContent = '';
    if (list) list.replaceChildren(h('div', { class: 'rail-empty', text: error.message }));
  }
}

function handleProjectPathInput() {
  clearTimeout(state.projectBrowser.debounceTimer);
  const raw = $('#project-path-input')?.value || '';
  const { dir, filter } = parseProjectPathInput(
    raw,
    state.projectBrowser.path,
    state.projectBrowser.home,
  );
  state.projectBrowser.filter = filter;
  state.projectBrowser.selectedIdx = 0;
  state.projectBrowser.arrowPicked = false;

  if (isSameDir(dir, state.projectBrowser.path, state.projectBrowser.home)) {
    renderProjectDirList();
    if (state.projectBrowser.truncated) {
      state.projectBrowser.debounceTimer = setTimeout(() => {
        void browseDirs(state.projectBrowser.path, {
          syncInput: false,
          filter,
          serverQuery: filter,
        });
      }, 120);
    }
    return;
  }

  state.projectBrowser.debounceTimer = setTimeout(() => {
    void browseDirs(dir, { syncInput: false, filter, serverQuery: '' });
  }, 120);
}

function renderProjectDirList() {
  const list = $('#project-dir-list');
  const countEl = $('#project-dir-count');
  const pathInput = $('#project-path-input');
  if (!list) return;
  const filter = (state.projectBrowser.filter || '').trim();
  const matches = filteredProjectDirs();
  const totalCount = state.projectBrowser.total || (state.projectBrowser.entries || []).length;
  if (countEl) {
    if (filter) {
      countEl.textContent = `${matches.length} / ${totalCount}${state.projectBrowser.truncated ? '+' : ''} folders`;
    } else {
      countEl.textContent = `${matches.length}${state.projectBrowser.truncated ? '+' : ''} folders`;
    }
  }
  if (!matches.length) {
    if (pathInput) pathInput.removeAttribute('aria-activedescendant');
    list.replaceChildren(
      h('div', {
        class: 'rail-empty',
        text: filter ? `No folders matching "${filter}"` : 'No subdirectories',
      }),
    );
    return;
  }
  const idx = Math.max(0, Math.min(state.projectBrowser.selectedIdx, matches.length - 1));
  state.projectBrowser.selectedIdx = idx;
  if (pathInput) pathInput.setAttribute('aria-activedescendant', `project-dir-opt-${idx}`);
  list.replaceChildren(
    ...matches.map((entry, rowIdx) =>
      h(
        'button',
        {
          type: 'button',
          id: `project-dir-opt-${rowIdx}`,
          class: rowIdx === idx ? 'dir-row active' : 'dir-row',
          role: 'option',
          'aria-selected': rowIdx === idx ? 'true' : 'false',
          title: entry.path,
          onclick: () => {
            void browseDirs(entry.path, { syncInput: true, trailingSlash: false, filter: '' });
            $('#project-path-input')?.focus();
          },
        },
        [
          h('span', { class: 'dir-icon', html: ICON.folder }),
          h('span', {}, renderHighlightedDirName(entry.name, filter)),
        ],
      ),
    ),
  );
  if (state.projectBrowser.arrowPicked) {
    $(`#project-dir-opt-${idx}`)?.scrollIntoView({ block: 'nearest' });
  }
}

async function submitAddProject() {
  const path = $('#project-path-input')?.value?.trim() || '';
  const name = $('#project-name-input')?.value?.trim() || '';
  if (!path) return toast('Enter a project directory path', 'error');
  const submitBtn = $('#btn-project-submit');
  if (submitBtn) submitBtn.disabled = true;
  try {
    const res = await api.projectAdd(path, name);
    state.sessions.projects = res.projects || [];
    state.sessions.standalone_sessions = res.standalone_sessions || state.sessions.standalone_sessions || [];
    if (res.project?.id) {
      state.collapsedProjects.delete(res.project.id);
      saveCollapsedProjects();
    }
    closeProjectModal();
    renderSessions();
    toast(`Added project ${res.project?.name || workspaceLabel(path)}`, 'ok');
    if (state.status?.configured && res.project?.path) {
      await newSession(res.project.path);
    } else {
      await refreshSessions();
    }
  } catch (error) {
    reportError(error);
  } finally {
    if (submitBtn) submitBtn.disabled = false;
  }
}

// ------------------------------------------------------------------- layout

const app = $('#app');
const scrim = $('#scrim');
const narrowInspector = window.matchMedia('(max-width: 1240px)');
const narrowRail = window.matchMedia('(max-width: 920px)');

function isInspectorOpen() {
  return narrowInspector.matches
    ? app.classList.contains('inspector-open')
    : !app.classList.contains('hide-inspector');
}

function syncInspectorButton() {
  const btn = $('#btn-inspector');
  if (btn) btn.classList.toggle('active', isInspectorOpen());
}

function syncLayout() {
  if (narrowRail.matches) {
    app.classList.add('hide-rail');
  } else {
    app.classList.remove('rail-open');
    scrim.hidden = true;
  }
  if (narrowInspector.matches) {
    app.classList.add('hide-inspector');
  } else {
    app.classList.remove('inspector-open');
    if (!narrowRail.matches) scrim.hidden = true;
  }
  syncInspectorButton();
}

function toggleRail() {
  closeSessionMenu();
  if (narrowRail.matches) {
    const open = app.classList.toggle('rail-open');
    app.classList.remove('inspector-open');
    scrim.hidden = !open;
  } else {
    app.classList.toggle('hide-rail');
  }
  syncInspectorButton();
}

function toggleInspector(force) {
  closeSessionMenu();
  if (narrowInspector.matches) {
    const open =
      force === undefined
        ? app.classList.toggle('inspector-open')
        : app.classList.toggle('inspector-open', force);
    app.classList.remove('rail-open');
    scrim.hidden = !open;
  } else if (force === undefined) {
    app.classList.toggle('hide-inspector');
  } else {
    app.classList.toggle('hide-inspector', !force);
  }
  syncInspectorButton();
}

/** Escape closes exactly one layer, topmost first, and reports whether it found
 *  one — otherwise a menu left open would also abort the turn behind it. */
function dismissTopLayer() {
  if (sessionMenuAnchor) return closeSessionMenu(true), true;
  if (!$('#vault-provider-pop')?.hidden) return closeVaultProviderPicker(), true;
  if (!$('#project-modal')?.hidden) return closeProjectModal(), true;
  if (!$('#optimize-modal').hidden) return closeOptimizeModal(), true;
  if (!$('#vault-modal').hidden) return closeVaultModal(), true;
  if (!$('#model-pop').hidden) return closeModelPicker(), true;
  if (!$('#agent-pop').hidden) return closeAgentPicker(), true;
  if (!$('#workflow-pop').hidden) {
    closeWorkflow();
    $('#btn-workflow').focus();
    return true;
  }
  if (!slashMenu.hidden) return hideSlashMenu(), true;
  const ctx = $('#ctx');
  if (ctx && (ctx.classList.contains('open') || (!ctx.classList.contains('dismissed') && ctx.matches(':hover, :focus-within')))) {
    ctx.classList.remove('open');
    ctx.classList.add('dismissed');
    $('#ctx-ring')?.setAttribute('aria-expanded', 'false');
    if (ctx.contains(document.activeElement)) $('#ctx-ring')?.blur();
    return true;
  }
  if (!scrim.hidden) {
    app.classList.remove('rail-open', 'inspector-open');
    scrim.hidden = true;
    syncInspectorButton();
    return true;
  }
  return false;
}

function openInspectorTab(tab) {
  state.tab = tab;
  for (const button of $$('.tabs button')) {
    const on = button.dataset.tab === tab;
    button.classList.toggle('active', on);
    button.setAttribute('aria-selected', String(on));
    button.tabIndex = on ? 0 : -1;
  }
  for (const pane of $$('.pane')) pane.hidden = pane.dataset.pane !== tab;
  state.paneKey = '';
  renderInspector();
  toggleInspector(true);
}

// ----------------------------------------------------------------- titlebar

function workspaceLabel(path) {
  if (!path) return '—';
  const parts = String(path).split(/[\\/]/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : path;
}

function renderTitlebar() {
  const status = state.status;
  const ws = $('#ws-path');
  const boundWs = status?.session_workspace ?? state.sessions?.active_workspace ?? null;
  if (boundWs) {
    ws.textContent =
      status?.active_project_name || state.sessions?.active_project_name || workspaceLabel(boundWs);
    ws.title = boundWs;
    ws.classList.remove('standalone');
  } else {
    ws.textContent = 'Standalone · No workspace';
    ws.title = 'Unbound session — no workspace attached';
    ws.classList.add('standalone');
  }
  ws.hidden = false;

  const vaultBtn = $('#btn-vault-open');
  if (vaultBtn) vaultBtn.title = 'Settings';
  renderSettingsSummary();

  // Context gauge: the top-bar token pill moved next to Send as a ring, with a
  // hover popover that expands into the numbers (COUI conic progress).
  const ctxLimit = Number(status?.context_limit ?? 0);
  const ctxUsed = Number(status?.context_tokens ?? status?.total_tokens ?? 0);
  const ctxP = ctxLimit > 0 ? Math.min(ctxUsed / ctxLimit, 1) : 0;
  const ctxEmpty = ctxLimit > 0 && ctxP <= 0.0005;
  const ring = $('#ctx-ring');
  if (ring) {
    ring.style.setProperty('--p', ctxP.toFixed(4));
    ring.classList.toggle('warn', ctxLimit > 0 && ctxP >= 0.6 && ctxP < 0.85);
    ring.classList.toggle('danger', ctxLimit > 0 && ctxP >= 0.85);
    ring.classList.toggle('unknown', ctxLimit === 0);
    ring.classList.toggle('empty', ctxEmpty);
    ring.title = ctxLimit > 0
      ? `${formatCount(ctxUsed)} / ${formatCount(ctxLimit)} tokens used`
      : `${formatCount(ctxUsed)} tokens used · context window unknown`;
  }
  const fill = $('#ctx-fill');
  if (fill) {
    fill.style.setProperty('--p', ctxP.toFixed(4));
    fill.classList.toggle('warn', ctxLimit > 0 && ctxP >= 0.6 && ctxP < 0.85);
    fill.classList.toggle('danger', ctxLimit > 0 && ctxP >= 0.85);
    fill.classList.toggle('unknown', ctxLimit === 0);
    fill.classList.toggle('empty', ctxEmpty);
    fill.classList.toggle('live', state.busy);
  }
  const pct = $('#ctx-pct');
  if (pct) pct.textContent = ctxLimit > 0 ? `${Math.round(ctxP * 100)}%` : '—';
  const session = $('#ctx-session');
  session.textContent = state.sessions?.title || state.sessions?.session_id || 'New chat';
  session.title = session.textContent;
  const usedEl = $('#ctx-used');
  if (usedEl) usedEl.textContent = formatCount(ctxUsed);
  const limitEl = $('#ctx-limit');
  if (limitEl) limitEl.textContent = ctxLimit > 0 ? formatCount(ctxLimit) : 'unknown';
  const cacheEl = $('#ctx-cache');
  if (cacheEl) {
    const rate = cacheHitRate(state.lastUsage);
    cacheEl.textContent = rate === null ? '—' : `${Math.round(rate * 100)}%`;
  }
  const modelEl = $('#ctx-model');
  if (modelEl) {
    const label = status?.orch_enabled
      ? `${status?.planner || '-'} → ${status?.executor || '-'}`
      : status?.configured
        ? status.model
        : 'none';
    modelEl.textContent = label && label.length > 34 ? `${label.slice(0, 33)}…` : label || 'none';
    modelEl.title = label || 'none';
  }

  updateComposer();
  $('#btn-stop').hidden = !(state.busy || status?.busy);
  const inputEl = $('#input');
  if (inputEl && !inputEl.disabled) {
    inputEl.placeholder = (state.busy || status?.busy)
      ? 'Send a message to interrupt the current task…'
      : 'Ask Myriad — type / for commands';
  }

  const orchOn = Boolean(status?.orch_enabled);
  const orchBtn = $('#btn-orch');
  if (orchBtn) {
    orchBtn.setAttribute('aria-checked', String(orchOn));
    orchBtn.setAttribute('aria-busy', String(state.orchPending));
    $('#composer')?.classList.toggle('orch', orchOn);
  }
  const modeSeg = $('#mode-seg');
  if (modeSeg) modeSeg.hidden = orchOn;

  const mode = status?.mode || 'offline';
  selectRoute(routeOverride);
  for (const button of $$('#mode-seg button')) {
    button.classList.toggle('active', button.dataset.mode === mode);
    button.setAttribute('aria-pressed',String(button.dataset.mode === mode));
  }

  const singleBtn = $('#btn-model');
  const orchSlots = $('#orch-slots');
  if (singleBtn && orchSlots) {
    singleBtn.hidden = orchOn;
    orchSlots.hidden = !orchOn;
  }

  for (const key of ['model', 'planner', 'executor']) {
    const badge = $('#' + key + '-effort');
    const level = status?.[key + '_effort'];
    badge.hidden = !level;
    badge.textContent = EFFORT_LABELS[level] || level || '';
  }
  if (orchOn) {
    const slots = $('#orch-slots');
    if (slots) {
      slots.classList.toggle('phase-plan', mode === 'plan');
      slots.classList.toggle('phase-exec', mode !== 'plan');
    }
    const pEl = $('#planner-current');
    const eEl = $('#executor-current');
    if (pEl) {
      pEl.textContent = shortModel(status?.planner);
      pEl.title = `Planner: ${status?.planner || '-'}`;
    }
    if (eEl) {
      eEl.textContent = shortModel(status?.executor);
      eEl.title = `Executor: ${status?.executor || '-'}`;
    }
  } else {
    const model = status?.configured ? status.model : 'Select model';
    const currentEl = $('#model-current');
    currentEl.textContent = model.length > 28 ? `${model.slice(0, 27)}…` : model;
    currentEl.title = model;
  }

  // The agent pill is part of the same capsule family as the model pill; its
  // label is the active agent, its menu the roster the backend advertises.
  const agentPicker = $('#agent-picker');
  if (agentPicker) {
    const agents = status?.agents || [];
    const active = status?.agent || agents[0]?.name || '';
    // No roster → no control. Hiding the wrapper (not just the button) keeps
    // the flex gap from leaving an empty slot at the far left of the bar.
    agentPicker.hidden = agents.length === 0;
    const label = $('#agent-current');
    if (label) {
      const text = active || 'Agent';
      label.textContent = text;
      label.title = text;
    }
    if (!agents.length) closeAgentPicker();
  }

  const offline = $('#hero-offline');
  if (offline) offline.hidden = Boolean(status?.configured);
}

async function setOrch(enabled) {
  if (modelChanges) await modelWrite;
  const button = $('#btn-orch');
  if (state.orchPending || enabled === Boolean(state.status?.orch_enabled)) return;
  if (button.disabled) return toast('Orch is unavailable in the current session mode', 'info');
  state.orchPending = true;
  const feedback = $('#orch-feedback');
  feedback.textContent = enabled ? 'Enabling Orch…' : 'Disabling Orch…';
  renderTitlebar();
  try {
    const result = await api.orch({ enabled });
    // Keep the acknowledged state even when the follow-up status request fails.
    if (typeof result?.orch_enabled === 'boolean') Object.assign(state.status, result);
    await refreshStatus(true);
    void refreshSessions();
  } catch (error) {
    if (error.status === 409) toast('Wait for the current task to finish', 'info');
    else reportError(error);
  } finally {
    state.orchPending = false;
    feedback.textContent = state.status?.orch_enabled ? 'Orch enabled' : 'Orch disabled';
    renderTitlebar();
  }
}

// The row handles native button activation. Only the track owns horizontal drags.
function wireOrchSwitch(button) {
  const track = $('.coui-switch', button);
  let drag = null;
  let suppressClick = false;
  const checked = () => button.getAttribute('aria-checked') === 'true';
  function cancel() {
    drag = null;
    track.classList.remove('dragging');
    track.style.removeProperty('--progress');
  }
  button.addEventListener('click', event => {
    if (event.detail && suppressClick) return;
    void setOrch(!checked());
  });
  button.addEventListener('pointerdown', () => { suppressClick = false; }, true);
  track.addEventListener('pointerdown', event => {
    if (button.disabled || state.orchPending || !event.isPrimary || event.button !== 0) return;
    track.setPointerCapture(event.pointerId);
    drag = { id: event.pointerId, x: event.clientX, y: event.clientY, start: checked(),
      direction: track.matches(':dir(rtl)') ? -1 : 1, time: event.timeStamp, last: 0, velocity: 0 };
  });
  track.addEventListener('pointermove', event => {
    if (drag?.id !== event.pointerId) return;
    const delta = (event.clientX - drag.x) * drag.direction;
    if (!suppressClick) {
      if (Math.abs(event.clientY - drag.y) > Math.max(4, Math.abs(delta))) {
        suppressClick = true;
        return cancel();
      }
      if (Math.abs(delta) < 4) return;
      suppressClick = true;
      track.classList.add('dragging');
    }
    drag.velocity = (delta - drag.last) / Math.max(1, event.timeStamp - drag.time);
    drag.time = event.timeStamp;
    drag.last = delta;
    drag.progress = Math.max(0, Math.min(1, Number(drag.start) + delta / 20));
    track.style.setProperty('--progress', drag.progress);
  });
  track.addEventListener('pointerup', event => {
    if (drag?.id !== event.pointerId) return;
    const { start, progress, velocity, time } = drag;
    cancel();
    if (progress == null || checked() !== start || button.disabled || state.orchPending) return;
    const flick = event.timeStamp - time < 80 && Math.abs(velocity) >= 1;
    void setOrch(flick ? velocity > 0 : progress > 0.5);
  });
  track.addEventListener('lostpointercapture', cancel);
  track.addEventListener('pointercancel', cancel);
  return cancel;
}

async function setAgent(name) {
  if (modelChanges) await modelWrite;
  try {
    const res = await api.orch({ agent: name });
    toast(res?.message || `agent → ${name}`, 'ok');
    await Promise.all([refreshStatus(), refreshSessions()]);
  } catch (error) {
    reportError(error);
  }
}

async function setMode(mode) {
  if (modelChanges) await modelWrite;
  try {
    await api.orch({ mode });
    toast(mode === 'plan' ? 'Plan mode — read-only tools' : 'Execute mode — plan approved', 'ok');
    await refreshStatus();
  } catch (error) {
    reportError(error);
  }
}

function activeTarget() {
  return state.status?.orch_enabled ? (state.status.mode === 'plan' ? 'planner' : 'executor') : 'active';
}

function slotKey(target) {
  return target === 'active' ? 'model' : target;
}

// Serialize writes. Capture the role at input time, not when the server replies.
// Polls started before an acknowledgement cannot overwrite it.
let modelWrite = Promise.resolve();
let modelChanges = 0;
const pendingSelections = new Map();

function saveSelection(target, spec) {
  const key = slotKey(target);
  const session = state.status?.session_id;
  pendingSelections.set(key, spec);
  modelChanges++;
  modelWrite = modelWrite.then(async () => {
    try {
      if (session !== state.status?.session_id) return;
      const result = await api.orch({ [key]: spec });
      if (session !== state.status?.session_id) return;
      ++statusRequest;
      statusInFlight = false;
      Object.assign(state.status, result);
      renderTitlebar();
      if (modelChanges === 1 && spec.reasoning_effort && result[key + '_effort'] !== spec.reasoning_effort) {
        toast('Effort unavailable for this model. Using the provider default.', 'info');
      }
    } catch (error) {
      reportError(error);
      await refreshStatus(true);
    } finally {
      if (pendingSelections.get(key) === spec) pendingSelections.delete(key);
      modelChanges--;
      if (!modelChanges && !$('#model-pop').hidden) {
        const focused = document.activeElement?.matches('.coui-slider-input');
        if (!$('.coui-slider[data-dragging="true"]')) {
          renderModelList();
          if (focused) $('#effort-row input')?.focus({ preventScroll: true });
        }
      }
    }
  });
  return modelWrite;
}

function setModel(id, target = state.pickerTarget, requested, provider) {
  const key = slotKey(target);
  const currentProvider = state.status?.[key + '_provider'];
  const same = id === state.status?.[key] && (!provider || provider === currentProvider);
  let effort = requested;
  if (effort === undefined) {
    const pending = pendingSelections.get(key);
    if (pending?.model === id && (!provider || pending.provider === provider)) return modelWrite;
    if (same) effort = state.status?.[key + '_effort'];
    else if (!provider) effort = effortsFor(id, target).at(-1);
  }
  return saveSelection(target, {
    model: id,
    provider: provider || (same && currentProvider) || undefined,
    reasoning_effort: effort || null,
  });
}

function modelCommand(argument, target) {
  const [raw, effort, extra] = argument.trim().split(/\s+/);
  if (!raw) return openModelPicker(false, target);
  const slash = raw.indexOf('/');
  const qualified = slash > 0 && !state.models.some(m => m.id === raw);
  const id = qualified ? raw.slice(slash + 1) : raw;
  const provider = qualified ? raw.slice(0, slash) : undefined;
  const requested = effort?.toLowerCase();
  const levels = qualified ? [] : effortsFor(id, target);
  const auto = requested === 'auto' || requested === 'default';
  if (!id || extra || (requested && !auto &&
      (!normalizeEfforts([requested]).length || (levels.length && !levels.includes(requested))))) {
    return toast('Choose a model and an advertised effort or Auto', 'error');
  }
  return setModel(id, target, auto ? null : requested, provider);
}

// -------------------------------------------------------------- model picker

function openModelPicker(refresh, target = null) {
  const pop = $('#model-pop');
  if (target) {
    state.pickerTarget = target;
    pop.hidden = false;
  } else {
    state.pickerTarget = activeTarget();
    pop.hidden = !pop.hidden;
  }
  const open = !pop.hidden;
  $('#btn-model')?.setAttribute('aria-expanded', String(open));
  if (open) {
    // Every open starts from the full catalog: a stale filter looks like an
    // empty provider.
    state.modelFilter = '';
    const filterEl = $('#model-filter');
    if (filterEl) filterEl.value = '';
    // One stale-catalog retry is allowed per picker open.
    state.modelsRefetchScheduled = false;
    syncPickerMeta();
    renderModelList();
    filterEl?.focus();
    if (refresh || !state.models.length) loadModels();
  }
}

function closeModelPicker() {
  const pop = $('#model-pop');
  if (pop) pop.hidden = true;
  $('#btn-model')?.setAttribute('aria-expanded', 'false');
}

// Same Menu geometry as the model list: 40dp capsules, 12% primary tint on the
// active row, tick at the row end. Descriptions stay in the tooltip so a two
// word agent name never gets squeezed by its own subtitle.
function renderAgentMenu() {
  const list = $('#agent-list');
  if (!list) return;
  const agents = state.status?.agents || [];
  const active = state.status?.agent || '';
  if (!agents.length) {
    list.replaceChildren(
      h('div', { class: 'menu-empty' }, [
        h('strong', { text: 'No agents' }),
        'The backend advertises no agent roster.',
      ]),
    );
    return;
  }
  list.replaceChildren(
    ...agents.map((agent) => {
      const current = agent.name === active;
      return h(
        'button',
        {
          type: 'button',
          class: `menu-row${current ? ' current' : ''}`,
          role: 'option',
          'aria-selected': String(current),
          title: agent.description || agent.name,
          onclick: () => {
            closeAgentPicker();
            if (!current) setAgent(agent.name);
          },
        },
        [
          h('span', { class: 'menu-label', text: agent.name }),
          h('i', { class: 'menu-check', html: current ? ICON.check : '' }),
        ],
      );
    }),
  );
}

function openAgentPicker() {
  const pop = $('#agent-pop');
  if (!pop) return;
  closeModelPicker();
  const open = pop.hidden;
  pop.hidden = !open;
  $('#btn-agent')?.setAttribute('aria-expanded', String(open));
  if (open) {
    renderAgentMenu();
    $('#agent-list .current')?.scrollIntoView({ block: 'nearest' });
  }
}

function closeAgentPicker() {
  const pop = $('#agent-pop');
  if (pop) pop.hidden = true;
  $('#btn-agent')?.setAttribute('aria-expanded', 'false');
}

function syncPickerMeta() {
  const seg = $('#picker-target-seg');
  if (seg) {
    seg.hidden = !Boolean(state.status?.orch_enabled);
    for (const btn of $$('button', seg)) {
      const active = btn.dataset.target === state.pickerTarget;
      btn.classList.toggle('active', active);
      btn.setAttribute('aria-pressed', String(active));
    }
  }
  renderEffortRow();
}

// Reasoning effort is a separate field from the model id, and the catalog
// carries the levels each model actually exposes. A model that advertises no
// reasoning gets no effort row at all.
//
// Levels come only from the live catalog for the selected model. An effort
// the model does not advertise is dropped to the provider default by the
// kernel (no nearest-level clamp is invented).
const EFFORT_LABELS = {
  off: 'Off',
  none: 'None',
  minimal: 'Min',
  low: 'Low',
  medium: 'Med',
  high: 'High',
  xhigh: 'XHigh',
  max: 'Max',
};

/**
 * Open vocabulary: lowercase, de-duplicated, preserving catalog order.
 * A gateway-added future level (`ultra`) must render as-is; only malformed
 * tokens are dropped.
 */
function normalizeEfforts(efforts) {
  const seen = new Set();
  const out = [];
  for (const raw of efforts || []) {
    if (typeof raw !== 'string') continue;
    const effort = raw.trim().toLowerCase();
    if (/^[a-z0-9](?:[a-z0-9_.-]{0,30}[a-z0-9])?$/.test(effort) && !seen.has(effort)) {
      seen.add(effort);
      out.push(effort);
    }
  }
  return out;
}

/** Model id the picker is currently pointed at. */
function targetModel() {
  return state.status?.[slotKey(state.pickerTarget)];
}

function targetEffort() {
  return state.status?.[slotKey(state.pickerTarget) + '_effort'] || '';
}

/** Levels advertised by a model id, in catalog order. */
function effortsFor(model, target = state.pickerTarget) {
  const key = slotKey(target);
  const levels = state.status?.[key + '_levels'];
  if (model === state.status?.[key] && Array.isArray(levels)) return normalizeEfforts(levels);
  const entry = state.models.find((item) => item.id === model);
  return entry ? normalizeEfforts(entry.reasoning_efforts) : [];
}

function renderEffortRow() {
  const row = $('#effort-row');
  if (!row) return;
  const model = targetModel();
  const levels = effortsFor(model);
  const active = targetEffort();
  const target = state.pickerTarget;
  let lastChoice = active;
  // No capabilities → no knob. Hiding is the honest state; a greyed ladder
  // would imply the model has levels it does not accept.
  row.hidden = levels.length === 0;
  if (row.hidden) {
    row.replaceChildren();
    return;
  }
  const stops = [
    { value: '', label: 'Auto' },
    ...levels.map((level) => ({
      value: level,
      label: EFFORT_LABELS[level] || level,
    })),
  ];
  const foundIdx = stops.findIndex((s) => s.value === active);
  const activeIdx = foundIdx >= 0 ? foundIdx : 0;
  const maxIdx = Math.max(1, stops.length - 1);
  const ratio = stops.length > 1 ? activeIdx / maxIdx : 0;

  const valueEl = h('span', { class: 'effort-value', text: stops[activeIdx].label });
  const tickEls = stops.map((_, index) =>
    h('span', {
      class: 'coui-slider-tick',
      'data-active': String(index <= activeIdx),
      'data-current': String(index === activeIdx),
    }),
  );
  const rangeEl = h('input', {
    type: 'range',
    class: 'coui-slider-input',
    min: 0,
    max: stops.length - 1,
    step: 1,
    value: activeIdx,
    'aria-label': 'Reasoning effort',
    'aria-valuetext': stops[activeIdx].label,
  });
  const sliderEl = h(
    'div',
    {
      class: 'coui-slider',
      style: `--ratio:${ratio}`,
      'data-dragging': 'false',
    },
    [
      h('div', { class: 'coui-slider-track' }, [
        h('div', { class: 'coui-slider-fill' }),
        h('div', { class: 'coui-slider-ticks' }, tickEls),
      ]),
      h('div', { class: 'coui-slider-thumb' }),
      rangeEl,
    ],
  );

  const syncVisual = (idx) => {
    const clamped = Math.max(0, Math.min(stops.length - 1, idx));
    const nextRatio = stops.length > 1 ? clamped / maxIdx : 0;
    sliderEl.style.setProperty('--ratio', String(nextRatio));
    valueEl.textContent = stops[clamped].label;
    rangeEl.setAttribute('aria-valuetext', stops[clamped].label);
    tickEls.forEach((tick, i) => {
      tick.dataset.active = String(i <= clamped);
      tick.dataset.current = String(i === clamped);
    });
  };

  rangeEl.addEventListener('pointerdown', () => {
    sliderEl.dataset.dragging = 'true';
  });
  const endDrag = () => {
    sliderEl.dataset.dragging = 'false';
  };
  rangeEl.addEventListener('pointerup', endDrag);
  rangeEl.addEventListener('pointercancel', endDrag);
  rangeEl.addEventListener('input', () => {
    syncVisual(Number(rangeEl.value));
  });
  rangeEl.addEventListener('change', () => {
    const idx = Number(rangeEl.value);
    const chosen = stops[idx];
    if (!chosen) return;
    syncVisual(idx);
    if (chosen.value !== lastChoice) {
      lastChoice = chosen.value;
      void setModel(model, target, chosen.value);
    }
  });

  row.replaceChildren(
    h('div', { class: 'effort-head' }, [
      h('span', { class: 'effort-label', text: 'Reasoning' }),
      valueEl,
    ]),
    sliderEl,
    h('div', { class: 'effort-ends' }, [
      h('span', { text: stops[0].label }),
      h('span', { text: stops[stops.length - 1].label }),
    ]),
  );
}

function renderModelList() {
  const list = $('#model-list');
  const filter = state.modelFilter.toLowerCase();
  const current = targetModel();
  const models = state.models.filter((model) =>
    !filter ||
    model.id.toLowerCase().includes(filter) ||
    (model.owned_by || '').toLowerCase().includes(filter),
  );

  if (!models.length) {
    list.replaceChildren(
      h('div', { class: 'menu-empty' }, [
        h('strong', { text: state.models.length ? 'No match' : 'No catalog' }),
        state.models.length
          ? 'Nothing in the catalog matches that filter.'
          : state.modelsError || 'Add a provider key in the vault, then reopen this menu.',
      ]),
    );
  } else {
    list.replaceChildren(
      ...models.map((model) => {
        const active = Boolean(current && current === model.id);
        const detail = [model.name || model.owned_by, model.recommended_api]
          .filter(Boolean)
          .join(' · ');
        const effort = active ? targetEffort() : '';
        return h(
          'button',
          {
            class: `menu-row ${active ? 'current' : ''}`,
            type: 'button',
            role: 'option',
            'aria-selected': String(active),
            title: detail ? `${model.id} — ${detail}` : model.id,
            onclick: () => {
              closeModelPicker();
              setModel(model.id);
            },
          },
          [
            h('span', { class: 'menu-label', text: model.id }),
            model.context_limit || effort
              ? h('span', {
                  class: 'menu-meta',
                  text: [model.context_limit ? formatCount(model.context_limit) : '', effort]
                    .filter(Boolean)
                    .join(' · '),
                })
              : null,
            h('i', { class: 'menu-check', html: active ? ICON.check : '' }),
          ],
        );
      }),
    );
  }

  // A COUI menu has no footer chrome: the note only exists when it must.
  const foot = $('#model-foot');
  if (foot) {
    foot.hidden = !state.modelsError;
    foot.textContent = state.modelsError || '';
  }
  renderEffortRow();
  const rule = $('#model-rule');
  if (rule) rule.hidden = !models.length || $('#effort-row')?.hidden !== false;
}

async function loadModels() {
  try {
    const data = await api.models();
    state.models = data.models || [];
    state.modelsError = data.error || null;
    // A stale response means the server is refreshing its catalog in the
    // background: schedule exactly one delayed re-fetch to pick up the
    // fresh effort ladders (re-armed on each picker open).
    if (data.stale && !state.modelsRefetchScheduled) {
      state.modelsRefetchScheduled = true;
      setTimeout(() => {
        void loadModels();
      }, 1500);
    }
  } catch (error) {
    state.models = [];
    state.modelsError = error.message;
  }
  renderModelList();
}

// --------------------------------------------------------------------- rail

let sessionsSig = null;

let sessionMenuAnchor = null;

function closeSessionMenu(restoreFocus = false) {
  if (!sessionMenuAnchor) return;
  $('#session-menu').remove();
  const anchor = sessionMenuAnchor;
  sessionMenuAnchor = null;
  if (restoreFocus) anchor.focus({ preventScroll: true });
  anchor.setAttribute('aria-expanded', 'false');
}

function toggleSessionMenu(anchor, session) {
  const wasOpen = sessionMenuAnchor === anchor;
  closeSessionMenu();
  if (wasOpen) return;
  sessionMenuAnchor = anchor;
  anchor.setAttribute('aria-expanded', 'true');
  const menu = h('div', {
    id: 'session-menu', class: 'menu', role: 'menu',
    'aria-label': `Actions for ${session.title || session.id}`,
  });
  const action = (label, icon, onclick, danger = false) => h('button', {
    type: 'button', role: 'menuitem', tabindex: '-1',
    class: `menu-row${danger ? ' danger' : ''}`, onclick,
  }, [h('i', { html: icon, 'aria-hidden': 'true' }), h('span', { text: label })]);

  function confirmDelete() {
    menu.replaceChildren(
      action('Confirm delete', ICON.trash, () => {
        closeSessionMenu(true);
        deleteSession(session.id);
      }, true),
      action('Cancel', ICON.close, () => closeSessionMenu(true)),
    );
    menu.lastElementChild.focus({ preventScroll: true });
  }
  menu.append(
    action('Rename', ICON.edit, () => {
      closeSessionMenu(true);
      promptRenameSession(session);
    }),
    action('Delete', ICON.trash, confirmDelete, true),
  );
  menu.onkeydown = (event) => {
    if (event.key === 'Tab') return closeSessionMenu(true);
    const items = $$('.menu-row', menu);
    const index = items.indexOf(document.activeElement);
    const next = {
      ArrowDown: (index + 1) % items.length,
      ArrowUp: (index + items.length - 1) % items.length,
      Home: 0,
      End: items.length - 1,
    }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    items[next].focus({ preventScroll: true });
  };

  // Mount outside the scrolling, blurred rail so the glass can sample the page.
  document.body.append(menu);
  const rect = anchor.getBoundingClientRect();
  const above = rect.bottom + menu.offsetHeight + 16 > innerHeight && rect.top > innerHeight / 2;
  const top = above ? rect.top - menu.offsetHeight - 6 : rect.bottom + 6;
  menu.style.top = `${Math.max(8, Math.min(top, innerHeight - menu.offsetHeight - 8))}px`;
  menu.style.left = `${Math.max(8, Math.min(rect.right - menu.offsetWidth, innerWidth - menu.offsetWidth - 8))}px`;
  menu.style.transformOrigin = above ? 'bottom right' : 'top right';
  menu.firstElementChild.focus({ preventScroll: true });
}

function buildSessionRow(s, activeId) {
  const isActive = s.id === activeId;
  const age = drafts.has(s.id) ? 'Draft' : formatAge(s.updated_at_ms);
  const label = s.title || s.id;
  const tip = [label, `${s.message_count} msg`, age].filter(Boolean).join(' · ');
  return h(
    'div',
    {
      class: `item session-row ${isActive ? 'selected' : ''}`,
      title: s.preview || tip,
    },
    [
      h('i', { class: `dot-status ${isActive ? 'active' : ''}` }),
      h(
        'button',
        {
          type: 'button',
          class: 'session-open',
          'aria-current': isActive ? 'true' : null,
          onclick: () => resumeSession(s.id),
        },
        [
          h('span', { class: 'title', text: label }),
          age ? h('span', { class: 'session-age', text: age }) : null,
        ],
      ),
      h('div', { class: 'session-actions' }, [
        h('button', {
          class: 'icon-btn tiny', type: 'button', title: 'Session actions',
          'aria-label': `Actions for ${label}`, 'aria-haspopup': 'menu', 'aria-expanded': 'false',
          html: ICON.more,
          onclick: (event) => toggleSessionMenu(event.currentTarget, s),
        }),
      ]),
    ],
  );
}

function toggleProjectCollapse(projectId) {
  if (!projectId) return;
  if (state.collapsedProjects.has(projectId)) state.collapsedProjects.delete(projectId);
  else state.collapsedProjects.add(projectId);
  saveCollapsedProjects();
  renderSessions();
}

function promptRenameProject(project) {
  const next = window.prompt('Rename project:', project.name || workspaceLabel(project.path));
  if (next && next.trim()) {
    void renameProject(project.id, next.trim());
  }
}

async function renameProject(projectId, name) {
  try {
    const data = await api.projectRename(projectId, name);
    state.sessions.projects = data.projects || [];
    state.sessions.standalone_sessions = data.standalone_sessions || state.sessions.standalone_sessions || [];
    renderSessions();
    await refreshStatus();
    toast(`Project renamed → ${name}`, 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function deleteProject(project) {
  try {
    const data = await api.projectDelete(project.id);
    state.sessions.projects = data.projects || [];
    state.sessions.standalone_sessions = data.standalone_sessions || state.sessions.standalone_sessions || [];
    renderSessions();
    toast(`Removed project ${project.name}`, 'ok');
  } catch (error) {
    reportError(error);
  }
}

function renderSessions() {
  const list = $('#session-list');
  const {
    configured,
    session_id: activeId,
    standalone_sessions: standalone = [],
    projects = [],
    active_project_id: activeProjectId = null,
  } = state.sessions;
  const collapsed = [...state.collapsedProjects].sort();
  const draftIds = [...drafts.keys()].sort();
  const sig = JSON.stringify([
    Boolean(configured),
    activeId || '',
    activeProjectId || '',
    collapsed,
    draftIds,
    standalone.map((s) => [s.id, s.title || '', s.message_count || 0, s.updated_at_ms || 0]),
    projects.map((p) => [
      p.id,
      p.name,
      p.path,
      Boolean(p.registered),
      (p.sessions || []).map((s) => [s.id, s.title || '', s.message_count || 0, s.updated_at_ms || 0]),
    ]),
  ]);
  if (sig === sessionsSig && list.firstChild) return;
  closeSessionMenu();
  sessionsSig = sig;

  const standaloneSection = h('section', { class: 'rail-section', 'aria-label': 'Sessions' }, [
    h('div', { class: 'rail-section-head' }, [
      h('span', { text: 'Sessions', title: 'Standalone chats without a bound workspace' }),
      h('button', {
        type: 'button',
        class: 'icon-btn tiny',
        title: 'New standalone session',
        'aria-label': 'New standalone session',
        html: ICON.plus,
        onclick: () => newSession(null),
      }),
    ]),
    h(
      'div',
      { class: 'list' },
      standalone.length
        ? standalone.map((s) => buildSessionRow(s, activeId))
        : [
            h('div', {
              class: 'rail-empty',
              text: configured ? 'No standalone sessions' : 'Configure a key in Vault to start',
            }),
          ],
    ),
  ]);

  const projectNodes = projects.length
    ? projects.map((project) => {
        const isCollapsed = state.collapsedProjects.has(project.id);
        const isCurrent = project.id === activeProjectId;
        const pSessions = project.sessions || [];
        const actions = [
          h('button', {
            type: 'button',
            class: 'icon-btn tiny',
            title: `New session in ${project.name}`,
            'aria-label': `New session in ${project.name}`,
            html: ICON.plus,
            onclick: (e) => {
              e.stopPropagation();
              state.collapsedProjects.delete(project.id);
              saveCollapsedProjects();
              void newSession(project.path);
            },
          }),
        ];
        if (project.registered) {
          actions.push(
            h('button', {
              type: 'button',
              class: 'icon-btn tiny',
              title: `Rename ${project.name}`,
              'aria-label': `Rename ${project.name}`,
              html: ICON.edit,
              onclick: (e) => {
                e.stopPropagation();
                promptRenameProject(project);
              },
            }),
            h('button', {
              type: 'button',
              class: 'icon-btn tiny',
              title: `Remove ${project.name} from sidebar`,
              'aria-label': `Remove ${project.name}`,
              html: ICON.trash,
              onclick: (e) => {
                e.stopPropagation();
                void deleteProject(project);
              },
            }),
          );
        }

        return h(
          'div',
          {
            class: `project-group ${isCollapsed ? 'collapsed' : ''} ${isCurrent ? 'active-project' : ''}`,
          },
          [
            h('div', { class: 'project-row' }, [
              h(
                'button',
                {
                  type: 'button',
                  class: 'project-toggle',
                  title: project.path,
                  'aria-expanded': String(!isCollapsed),
                  onclick: () => toggleProjectCollapse(project.id),
                },
                [
                  h('span', { class: 'project-chevron', html: ICON.chevron }),
                  h('span', { class: 'project-folder', html: ICON.folder }),
                  h('span', { class: 'project-name', text: project.name }),
                  h('span', { class: 'project-count', text: String(pSessions.length) }),
                ],
              ),
              h('div', { class: 'project-actions' }, actions),
            ]),
            h(
              'div',
              { class: 'project-sessions', hidden: isCollapsed },
              pSessions.length
                ? pSessions.map((s) => buildSessionRow(s, activeId))
                : [h('div', { class: 'rail-empty nested', text: 'No sessions yet — click + to start' })],
            ),
          ],
        );
      })
    : [h('div', { class: 'rail-empty', text: 'No projects added — click + to bind a workspace' })];

  const projectsSection = h('section', { class: 'rail-section', 'aria-label': 'Projects' }, [
    h('div', { class: 'rail-section-head' }, [
      h('span', { text: 'Projects', title: 'Workspace-bound projects' }),
      h('button', {
        type: 'button',
        class: 'icon-btn tiny',
        title: 'Add project workspace',
        'aria-label': 'Add project workspace',
        html: ICON.plus,
        onclick: openProjectModal,
      }),
    ]),
    h('div', { class: 'list' }, projectNodes),
  ]);

  list.replaceChildren(standaloneSection, projectsSection);
}

function selectedTask() {
  return state.swarm.tasks.find((task) => task.id === state.selectedWorker) || null;
}

let vaultSig = null;

function renderVault() {
  const list = $('#vault-list');
  const providers = state.status?.vault_providers || [];
  const sig = providers.join('\u0000');
  // The 4s status poll calls this. Rebuilding identical DOM would drop focus
  // from a Remove button and swallow a click that straddles mousedown/mouseup.
  if (sig === vaultSig && list.firstChild) return;
  vaultSig = sig;
  if (!providers.length) {
    list.replaceChildren(h('div', { class: 'empty', text: 'No keys stored yet.' }));
    return;
  }
  list.replaceChildren(
    ...providers.map((provider) =>
      h('div', { class: 'item' }, [
        h('i', { class: 'dot-status merged' }),
        h('div', { class: 'stack' }, [h('span', { class: 'title', text: provider })]),
        h('button', {
          class: 'icon-btn small',
          type: 'button',
          title: `Remove ${provider} from the vault`,
          'aria-label': `Remove ${provider}`,
          html: ICON.trash,
          onclick: () => removeKey(provider),
        }),
      ]),
    ),
  );
}

// ---------------------------------------------------------------- inspector

function card(title, body, actions = []) {
  return h('div', { class: 'card' }, [
    h('div', { class: 'card-head' }, [h('h3', { text: title }), ...actions]),
    ...[].concat(body),
  ]);
}

function stat(value, label) {
  return h('div', { class: 'stat' }, [
    h('div', { class: 'value', text: value }),
    h('div', { class: 'label', text: label }),
  ]);
}

function emptyCard(title, detail) {
  return h('div', { class: 'card' }, [
    h('div', { class: 'empty' }, [h('strong', { text: title }), detail]),
  ]);
}

function renderInspectorTabCounts() {
  const swarmCount = (state.swarm?.tasks || []).length;
  const agentsCount = (state.subagents || []).length;
  const boardCount = (state.swarm?.events || []).length;
  const reviewCount = (state.sessionDiff?.files || []).length;
  const setBadge = (id, count) => {
    const el = $(id);
    if (!el) return;
    if (count > 0) {
      el.textContent = count > 99 ? '99+' : String(count);
      el.hidden = false;
    } else {
      el.textContent = '';
      el.hidden = true;
    }
  };
  setBadge('#tab-count-swarm', swarmCount);
  setBadge('#tab-count-agents', agentsCount);
  setBadge('#tab-count-board', boardCount);
  setBadge('#tab-count-review', reviewCount);
}

function renderInspector() {
  renderInspectorTabCounts();
  const task = selectedTask();
  const key = `${state.tab}:${state.swarm.connected}:${state.swarm.source}:${task?.id || '-'}:${state.selectedSubagent || '-'}`;
  const rebuilt = key !== state.paneKey;
  state.paneKey = key;
  if (state.tab === 'swarm') renderSwarmPane(task, rebuilt);
  else if (state.tab === 'agents') renderAgentsPane();
  else if (state.tab === 'board') renderBoardPane();
  else if (state.tab === 'context') renderContextPane();
  else if (state.tab === 'review') {
    renderReviewPane(rebuilt);
    if (rebuilt || (!state.sessionDiff && !state.sessionDiffError)) refreshSessionDiff();
  }
}

async function selectSubagent(id) {
  state.selectedSubagent = id || null;
  state.subagentDetail = null;
  if (!id) {
    renderInspector();
    return;
  }
  state.subagentLoading = true;
  renderInspector();
  try {
    state.subagentDetail = await api.subagentDetail(id);
  } catch (error) {
    reportError(error);
  } finally {
    state.subagentLoading = false;
    renderInspector();
  }
}

function renderAgentsPane() {
  const pane = $('#pane-agents');
  if (!pane) return;
  const list = state.subagents || [];
  if (!state.selectedSubagent) {
    if (!list.length) {
      return pane.replaceChildren(
        emptyCard(
          'No background subagents',
          'Subagents spawned in this session run in the background and appear here for live inspection and steering.',
        ),
      );
    }
    return pane.replaceChildren(
      card('Session Subagents', [
        h('div', { class: 'list' }, list.map((sub) =>
          h('button', {
            class: 'item',
            type: 'button',
            onclick: () => selectSubagent(sub.id),
          }, [
            h('i', { class: `dot-status ${sub.status === 'running' ? 'running' : 'done'}` }),
            h('div', { class: 'stack' }, [
              h('span', { class: 'title', text: `${sub.role || 'general'} · ${sub.id}` }),
              h('span', { class: 'sub', text: sub.preview || sub.title || sub.status }),
            ]),
            h('span', { class: 'meta', text: sub.model || `${sub.message_count || 0} msg` }),
          ]),
        )),
      ]),
    );
  }

  const detail = state.subagentDetail;
  const summary = list.find((s) => s.id === state.selectedSubagent);
  const backBtn = h('button', {
    class: 'btn small ghost',
    type: 'button',
    text: '← Back',
    onclick: () => selectSubagent(null),
  });
  if (state.subagentLoading && !detail) {
    return pane.replaceChildren(
      card(`Subagent ${state.selectedSubagent}`, [
        h('div', { class: 'empty', text: 'Loading child session…' }),
      ], [backBtn]),
    );
  }
  const status = detail?.status || summary?.status || 'done';
  const role = detail?.role || summary?.role || 'general';
  const model = detail?.model || summary?.model || '—';
  const items = detail?.transcript || [];
  const transcriptNodes = items.length
    ? items.map((item) => {
        if (item.type === 'user') {
          return h('div', { class: 'msg user' }, [h('div', { class: 'bubble', text: item.text || '' })]);
        }
        if (item.type === 'assistant') {
          return h('div', { class: 'turn-block md', html: renderMarkdown(item.text || '') });
        }
        if (item.type === 'tool') {
          return h('div', { class: 'tool', 'data-state': item.is_error ? 'error' : 'ok' }, [
            h('div', { class: 'tool-head' }, [
              h('i', { class: 'status' }),
              h('span', { class: 'name', text: item.name || 'tool' }),
              h('span', { class: 'summary', text: item.summary || item.name || '' }),
            ]),
          ]);
        }
        if (item.type === 'thinking') {
          return h('div', { class: 'thinking redacted' }, [
            h('i', { class: 'thinking-dot static' }),
            h('span', { class: 'thinking-title', text: item.redacted ? 'Thought · omitted' : (item.text || '').slice(0, 140) }),
          ]);
        }
        return null;
      }).filter(Boolean)
    : [h('div', { class: 'empty', text: 'No messages yet.' })];

  const controls = [
    h('form', {
      class: 'field-row',
      onsubmit: async (event) => {
        event.preventDefault();
        const inp = $('input', event.currentTarget);
        const instruction = inp?.value?.trim();
        if (!instruction) return;
        inp.value = '';
        try {
          await api.subagentSteer(state.selectedSubagent, instruction);
          toast('Sent instruction to subagent', 'ok');
          await selectSubagent(state.selectedSubagent);
        } catch (error) {
          reportError(error);
        }
      },
    }, [
      h('input', {
        type: 'text',
        placeholder: status === 'running' ? 'Interrupt & steer subagent now…' : 'Send follow-up to subagent…',
        spellcheck: 'false',
      }),
      h('button', { class: 'btn small primary', type: 'submit', text: status === 'running' ? 'Steer' : 'Send' }),
    ]),
  ];
  if (status === 'running') {
    controls.unshift(
      h('div', { class: 'actions-row' }, [
        h('button', {
          class: 'btn small danger',
          type: 'button',
          text: 'Stop subagent',
          onclick: async () => {
            try {
              await api.subagentCancel(state.selectedSubagent);
              toast('Stop signalled to subagent', 'info');
              await selectSubagent(state.selectedSubagent);
            } catch (error) {
              reportError(error);
            }
          },
        }),
      ]),
    );
  }

  pane.replaceChildren(
    card(`${role} · ${state.selectedSubagent}`, [
      h('dl', { class: 'kv' }, [
        h('dt', { text: 'status' }),
        h('dd', { text: status }),
        h('dt', { text: 'model' }),
        h('dd', { text: model }),
      ]),
      ...controls,
    ], [backBtn]),
    card('Child Transcript', [
      h('div', { class: 'subagent-transcript' }, transcriptNodes),
    ]),
  );
}

function workerHeader(task) {
  const backBtn = h('button', {
    class: 'btn small ghost',
    type: 'button',
    text: '← Back',
    onclick: () => {
      state.selectedWorker = null;
      state.paneKey = '';
      renderInspector();
    },
  });
  const sourceLabel = state.swarm.source === 'session'
    ? 'in-process session'
    : state.swarm.source === 'daemon-session'
      ? 'daemon session'
      : 'myriadd daemon';
  return h('div', { class: 'card' }, [
    h('div', { class: 'card-head' }, [
      h('h3', { text: task.id }),
      h('span', { class: 'badge', id: 'worker-badge' }),
      backBtn,
    ]),
    h('div', { class: 'sub', text: task.title || '' }),
    h('dl', { class: 'kv' }, [
      h('dt', { text: 'model' }),
      h('dd', { id: 'worker-model' }),
      h('dt', { text: 'source' }),
      h('dd', { text: sourceLabel }),
      h('dt', { text: 'worktree' }),
      h('dd', { text: task.worktree ? task.worktree.split('/').slice(-2).join('/') : '—' }),
    ]),
  ]);
}

function syncWorkerHeader(task) {
  const log = state.workerLogs[task.id];
  const badge = $('#worker-badge');
  const model = $('#worker-model');
  if (!badge || !model) return;
  const paused = Boolean(task.paused ?? log?.paused);
  const kind = paused
    ? 'warn'
    : task.status === 'failed'
      ? 'err'
      : task.status === 'merged'
        ? 'ok'
        : 'run';
  badge.className = `badge ${kind}`;
  badge.textContent = paused ? 'paused' : task.status;
  model.textContent = task.model || log?.model || '—';
}

function workerActions(task) {
  const hasWorker = Boolean(task.worker);
  const isInPlace = task.worktree === 'in-place';
  const log = state.workerLogs[task.id];
  return h('div', { class: 'card' }, [
    h('div', { class: 'card-head' }, [h('h3', { text: 'Actions' })]),
    h('div', { class: 'actions-row' }, [
      h('button', {
        class: 'btn small primary',
        type: 'button',
        text: 'Verify & merge',
        disabled: !hasWorker || isInPlace,
        onclick: () => workerAction(task.id, 'verify', { target: 'main' }),
      }),
      h('button', {
        class: 'btn small',
        type: 'button',
        html: `${ICON.pause}<span>Pause</span>`,
        disabled: !hasWorker || isInPlace || log?.paused,
        onclick: () => workerAction(task.id, 'pause'),
      }),
      h('button', {
        class: 'btn small',
        type: 'button',
        html: `${ICON.play}<span>Resume</span>`,
        disabled: !hasWorker || isInPlace || !log?.paused,
        onclick: () => workerAction(task.id, 'resume'),
      }),
      h('button', {
        class: 'btn small danger',
        type: 'button',
        html: `${ICON.stop}<span>Kill</span>`,
        disabled: !hasWorker,
        onclick: () => workerAction(task.id, 'kill'),
      }),
    ]),
    h('form', {
      class: 'field-row',
      onsubmit: (event) => {
        event.preventDefault();
        const inputEl = $('input', event.currentTarget);
        if (!inputEl.value.trim()) return;
        workerAction(task.id, 'steer', { instruction: inputEl.value.trim() });
        inputEl.value = '';
      },
    }, [
      h('input', { type: 'text', placeholder: 'Steer this worker…', spellcheck: 'false' }),
      h('button', { class: 'btn small', type: 'submit', text: 'Steer' }),
    ]),
    h('form', {
      class: 'field-row',
      onsubmit: (event) => {
        event.preventDefault();
        const inputEl = $('input', event.currentTarget);
        if (!inputEl.value.trim()) return;
        workerAction(task.id, 'model', { model: inputEl.value.trim() });
        inputEl.value = '';
      },
    }, [
      h('input', { type: 'text', placeholder: 'Hot-swap worker model…', spellcheck: 'false' }),
      h('button', { class: 'btn small', type: 'submit', text: 'Set' }),
    ]),
  ]);
}

let swarmListSig = null;
let lastDiffSig = '';
let lastLogSig = '';

function renderSwarmPane(task, rebuilt) {
  const pane = $('#pane-swarm');
  if (!state.swarm.tasks.length) {
    swarmListSig = null;
    lastDiffSig = '';
    lastLogSig = '';
    if (pane.dataset.state === 'empty' && pane.firstChild) return;
    pane.dataset.state = 'empty';
    return pane.replaceChildren(
      emptyCard(
        'No active swarm',
        'Run /swarm <goal> in the composer to spawn parallel workers, or start myriadd for persistent worktree tasks.',
      ),
    );
  }
  pane.dataset.state = '';
  if (!task) {
    lastDiffSig = '';
    lastLogSig = '';
    const listSig = JSON.stringify(
      state.swarm.tasks.map((t) => [t.id, Boolean(t.paused), t.status, t.title || '', t.model || '']),
    );
    if (listSig === swarmListSig && pane.firstChild) return;
    swarmListSig = listSig;
    return pane.replaceChildren(
      card('Session Swarm Workers', [
        h('div', { class: 'list' }, state.swarm.tasks.map((t) =>
          h('button', {
            class: 'item',
            type: 'button',
            onclick: () => selectWorker(t.id),
          }, [
            h('i', { class: `dot-status ${t.paused ? 'paused' : t.status}` }),
            h('div', { class: 'stack' }, [
              h('span', { class: 'title', text: t.id }),
              h('span', { class: 'sub', text: t.title || t.status }),
            ]),
            h('span', { class: 'meta', text: t.model || t.status }),
          ]),
        )),
      ]),
    );
  }
  swarmListSig = null;

  if (rebuilt) {
    lastDiffSig = '';
    lastLogSig = '';
    pane.replaceChildren(
      workerHeader(task),
      workerActions(task),
      h('div', { class: 'card' }, [
        h('div', { class: 'card-head' }, [
          h('h3', { text: 'Worktree Diff' }),
          h('span', { class: 'meta', id: 'diff-stat' }),
        ]),
        h('div', { id: 'diff-body' }),
      ]),
      h('div', { class: 'card' }, [
        h('div', { class: 'card-head' }, [
          h('h3', { text: 'Worker Session History' }),
          h('span', { class: 'meta', id: 'log-meta' }),
        ]),
        h('pre', { class: 'log-view', id: 'log-view' }),
      ]),
    );
  }
  syncWorkerHeader(task);

  const diffSig = `${task.id}\u0000${state.workerDiffError || ''}\u0000${state.workerDiff}`;
  if (diffSig !== lastDiffSig) {
    lastDiffSig = diffSig;
    const body = $('#diff-body', pane);
    const diffSummary = diffStat(state.workerDiff);
    $('#diff-stat', pane).textContent = diffSummary ? `+${diffSummary.added} −${diffSummary.removed}` : '';
    if (state.workerDiffError) {
      body.replaceChildren(h('div', { class: 'diff-empty', text: state.workerDiffError }));
    } else if (!state.workerDiff.trim()) {
      body.replaceChildren(h('div', { class: 'diff-empty', text: 'No uncommitted changes in this worktree.' }));
    } else {
      body.innerHTML = renderDiff(state.workerDiff);
    }
  }

  const log = state.workerLogs[task.id] || { lines: [], next: 0 };
  const logSig = `${task.id}:${log.lines.length}:${log.next || 0}`;
  if (logSig !== lastLogSig) {
    lastLogSig = logSig;
    const view = $('#log-view', pane);
    const pinnedLog = view.scrollTop + view.clientHeight >= view.scrollHeight - 24;
    view.textContent = log.lines.length ? log.lines.join('\n') : 'No output yet.';
    if (pinnedLog) view.scrollTop = view.scrollHeight;
    $('#log-meta', pane).textContent = `${log.lines.length} lines`;
  }
}

let boardState = { mounted: false, lastSeq: -1, empty: false };

function buildBoardRow(event) {
  return h('div', { class: 'board-row' }, [
    h('span', { class: 'seq', text: `#${event.seq}` }),
    h('span', { class: `badge ${KIND_BADGE[event.kind] ?? ''}`, text: event.kind }),
    h('span', { class: 'text', title: event.message }, [
      event.task_id ? h('span', { class: 'task', text: `${event.task_id} ` }) : null,
      event.message,
    ]),
  ]);
}

function renderBoardPane() {
  const pane = $('#pane-board');
  if (!state.swarm.connected && !state.swarm.events.length) {
    if (!boardState.empty || !pane.firstChild) {
      pane.replaceChildren(
        emptyCard('Board is quiet', 'Member-to-member swarm events appear here in real time.'),
      );
    }
    boardState = { mounted: false, lastSeq: -1, empty: true };
    return;
  }
  const counts = state.swarm.counts || {};
  if (!boardState.mounted || !$('#board-feed-list', pane)) {
    const addTask = h('button', {
      class: 'icon-btn small',
      type: 'button',
      title: 'Add a swarm task',
      'aria-label': 'Add a swarm task',
      html: ICON.plus,
      onclick: () => {
        const form = $('#task-form', pane);
        if (!form) return;
        form.hidden = !form.hidden;
        if (!form.hidden) $('#task-id', pane)?.focus();
      },
    });
    const taskForm = h(
      'form',
      {
        class: 'inline-form',
        id: 'task-form',
        hidden: true,
        onsubmit: async (event) => {
          event.preventDefault();
          const id = $('#task-id', event.currentTarget).value.trim();
          const title = $('#task-title', event.currentTarget).value.trim();
          if (!id || !title) return toast('Task id and title are required', 'error');
          try {
            await api.taskAdd(id, title);
            toast(`Task ${id} added`, 'ok');
            event.currentTarget.reset();
            event.currentTarget.hidden = true;
            await refreshSwarm();
          } catch (error) {
            reportError(error);
          }
        },
      },
      [
        h('input', { type: 'text', id: 'task-id', placeholder: 'task id', spellcheck: 'false' }),
        h('input', { type: 'text', id: 'task-title', placeholder: 'title', spellcheck: 'false' }),
        h('div', { class: 'row' }, [
          h('button', { class: 'btn small primary', type: 'submit', text: 'Add task' }),
          h('button', {
            class: 'btn small ghost',
            type: 'button',
            text: 'Cancel',
            onclick: () => {
              $('#task-form', pane).hidden = true;
            },
          }),
        ]),
      ],
    );
    const statBox = (id, label) =>
      h('div', { class: 'stat' }, [
        h('div', { class: 'value', id, text: '0' }),
        h('div', { class: 'label', text: label }),
      ]);
    const head = card('Board', [
      taskForm,
      h('div', { class: 'stat-grid' }, [
        statBox('board-stat-tasks', 'tasks'),
        statBox('board-stat-running', 'running'),
        statBox('board-stat-merged', 'merged'),
        statBox('board-stat-failed', 'failed'),
      ]),
    ], [addTask]);
    const feed = h('div', { class: 'card' }, [
      h('div', { class: 'card-head' }, [
        h('h3', { text: 'Member Timeline' }),
        h('span', { class: 'meta', id: 'board-cursor', text: 'cursor 0' }),
      ]),
      h('div', { id: 'board-feed-list' }),
    ]);
    pane.replaceChildren(head, feed);
    boardState = { mounted: true, lastSeq: -1, empty: false };
  }

  $('#board-stat-tasks', pane).textContent = String(state.swarm.tasks.length);
  $('#board-stat-running', pane).textContent = String(counts.running ?? 0);
  $('#board-stat-merged', pane).textContent = String(counts.merged ?? 0);
  $('#board-stat-failed', pane).textContent = String(counts.failed ?? 0);
  $('#board-cursor', pane).textContent = `cursor ${state.swarm.cursor}`;

  const feedList = $('#board-feed-list', pane);
  const events = state.swarm.events;
  if (!events.length) {
    if (boardState.lastSeq !== -2) {
      feedList.replaceChildren(h('div', { class: 'empty', text: 'No board events yet.' }));
      boardState.lastSeq = -2;
    }
    return;
  }

  const recent = events.slice(-200);
  const newestSeq = recent[recent.length - 1].seq;
  if (boardState.lastSeq < 0 || recent[0].seq > boardState.lastSeq) {
    feedList.replaceChildren(...recent.map(buildBoardRow));
    boardState.lastSeq = newestSeq;
  } else if (newestSeq > boardState.lastSeq) {
    if (feedList.firstElementChild?.classList.contains('empty')) {
      feedList.replaceChildren();
    }
    for (const event of recent) {
      if (event.seq > boardState.lastSeq) {
        feedList.append(buildBoardRow(event));
      }
    }
    while (feedList.children.length > 200) {
      feedList.firstElementChild?.remove();
    }
    boardState.lastSeq = newestSeq;
  }
}

let contextSig = null;

function renderContextPane() {
  const pane = $('#pane-context');
  const scroll = pane.scrollTop;
  const data = state.optimize;
  const compaction = data?.compaction || {};
  const folds = data?.folds || [];
  const branches = state.sessions.branches || [];
  const lastPlan = state.status?.last_plan;
  const ctxLimit = Number(state.status?.context_limit ?? 0);
  const ctxUsed = Number(state.status?.context_tokens ?? state.status?.total_tokens ?? 0);
  const breakdown = state.status?.context_breakdown || null;
  const cacheRate = cacheHitRate(state.lastUsage);
  const sig = JSON.stringify([lastPlan, compaction, folds, branches, state.sessions.can_unrevert, ctxLimit, ctxUsed, breakdown, cacheRate]);
  // The 12s optimize poll calls this. Re-rendering identical data would wipe the
  // fold form mid-typing, so only rebuild when something it draws actually moved.
  if (sig === contextSig && pane.firstChild) return;
  contextSig = sig;
  const saved = compaction.raw_bytes
    ? Math.round((1 - (compaction.projected_bytes || 0) / compaction.raw_bytes) * 100)
    : 0;

  const nodes = [];
  const ctxP = ctxLimit > 0 ? Math.min(ctxUsed / ctxLimit, 1) : 0;
  const ctxEmpty = ctxLimit > 0 && ctxP <= 0.0005;
  const conicClass = [
    'conic',
    ctxLimit === 0 ? 'unknown' : '',
    ctxEmpty ? 'empty' : '',
    ctxLimit > 0 && ctxP >= 0.85 ? 'danger' : ctxLimit > 0 && ctxP >= 0.6 ? 'warn' : '',
    state.busy ? 'live' : '',
  ].filter(Boolean).join(' ');
  nodes.push(
    card('Context Window', [
      h('div', { class: 'ctx-pop-head' }, [
        h('span', { class: 'ctx-pop-title', text: ctxLimit > 0 ? `${formatCount(ctxUsed)} / ${formatCount(ctxLimit)} tok` : `${formatCount(ctxUsed)} tok` }),
        h('span', { class: 'ctx-pop-pct', text: ctxLimit > 0 ? `${Math.round(ctxP * 100)}%` : 'unknown' }),
      ]),
      h('div', { class: conicClass, style: `--p:${ctxP.toFixed(4)}` }, [
        h('i', { class: 'conic-rail' }),
        h('i', { class: 'conic-fill' }),
        h('i', { class: 'conic-head' }),
        h('i', { class: 'conic-glow' }),
      ]),
      h('div', { class: 'stat-grid' }, [
        stat(formatCount(breakdown?.system_tokens ?? 0), 'system'),
        stat(formatCount(breakdown?.message_tokens ?? 0), 'messages'),
        stat(formatCount(breakdown?.tool_tokens ?? 0), 'tools'),
        stat(cacheRate === null ? '—' : `${Math.round(cacheRate * 100)}%`, 'cache'),
      ]),
    ]),
  );

  if (lastPlan) {
    nodes.push(
      card('Active Orchestrator Plan', [
        h('div', { class: 'md', html: renderMarkdown(lastPlan) }),
      ]),
    );
  }

  nodes.push(
    card('Session Branches', [
      state.sessions.can_unrevert
        ? h('div', { class: 'actions-row', style: 'margin-bottom:8px' }, [
            h('button', {
              class: 'btn small primary',
              type: 'button',
              text: 'Unrevert last rollback',
              onclick: () => unrevertLast(),
            }),
          ])
        : null,
      branches.length
        ? h('div', { class: 'list' }, branches.map((branch) =>
            h('button', {
              class: `item ${branch.active ? 'selected' : ''}`,
              type: 'button',
              title: 'Click to rewind/switch to this branch',
              onclick: () => resumeBranch(branch.leaf),
            }, [
              h('i', { class: `dot-status ${branch.active ? 'active' : ''}` }),
              h('div', { class: 'stack' }, [
                h('span', { class: 'title', text: branch.label || 'untitled branch' }),
                h('span', { class: 'sub', text: `${branch.length} msg · ${branch.leaf.slice(0, 8)}` }),
              ]),
              h('span', { class: 'meta', text: branch.active ? 'active' : 'fork' }),
            ]),
          ))
        : h('div', { class: 'empty', text: 'Send a message to create the first branch.' }),
    ]),
  );

  nodes.push(
    card('Context Folding', [
      h('div', { class: 'stat-grid' }, [
        stat(String(compaction.total_messages ?? state.status?.messages ?? 0), 'messages'),
        stat(String(compaction.visible_messages ?? state.status?.messages ?? 0), 'visible'),
        stat(String(compaction.active_folds ?? 0), 'folds'),
        stat(`${Math.max(saved, 0)}%`, 'saved'),
      ]),
      h('form', {
        class: 'field-row',
        onsubmit: (event) => {
          event.preventDefault();
          setPin(Number(event.currentTarget.elements.index.value), true);
        },
      }, [
        h('input', { name: 'index', type: 'number', min: '0', required: true,
          max: String(Math.max(0, (compaction.visible_messages ?? 1) - 1)),
          placeholder: 'Visible index (0-based)', 'aria-label': 'Visible message index' }),
        h('button', { class: 'btn small', type: 'submit', text: 'Pin message',
          disabled: !compaction.visible_messages }),
      ]),
      ...(compaction.pinned || []).map((index) =>
        h('button', { class: 'btn small', text: `Unpin message ${index}`,
          onclick: () => setPin(index, false) })),
      h('form', {
        class: 'stack',
        onsubmit: (event) => {
          event.preventDefault();
          const form = event.currentTarget;
          const start = Number($('[name=start]', form).value || 0);
          const end = Number($('[name=end]', form).value || 0);
          const summary = $('[name=summary]', form).value.trim();
          foldRange(start, end, summary || `messages ${start}..=${end} folded from the hub`);
        },
      }, [
        h('div', { class: 'field-row' }, [
          h('input', { type: 'number', name: 'start', min: '0', value: '0', 'aria-label': 'start index' }),
          h('input', { type: 'number', name: 'end', min: '0', value: String(Math.max((compaction.visible_messages ?? 1) - 1, 0)), 'aria-label': 'end index' }),
        ]),
        h('input', { type: 'text', name: 'summary', placeholder: 'Summary shown in place of the range' }),
        h('button', { class: 'btn small primary', type: 'submit', text: 'Fold messages' }),
      ]),
      folds.length
        ? h('div', { class: 'list' }, folds.map((fold) =>
            h('div', { class: 'item' }, [
              h('i', { class: `dot-status ${fold.active ? 'waiting' : ''}` }),
              h('div', { class: 'stack' }, [
                h('span', { class: 'title', text: `${fold.id} · L${fold.level} · ${fold.start}..=${fold.end}` }),
                h('span', { class: 'sub', text: fold.summary }),
              ]),
              fold.active
                ? h('button', {
                    class: 'btn small ghost',
                    type: 'button',
                    text: 'Unfold',
                    onclick: () => unfold(fold.id),
                  })
                : h('span', { class: 'meta', text: 'inactive' }),
            ]),
          ))
        : null,
    ]),
  );

  pane.replaceChildren(...nodes);
  pane.scrollTop = scroll;
}

let reviewSig = null;

function renderReviewPane(force = false) {
  const pane = $('#pane-review');
  if (!pane) return;
  const data = state.sessionDiff;
  const error = state.sessionDiffError;
  const sig = JSON.stringify([data?.session_id, data?.stat, data?.diff?.length, error]);
  if (!force && sig === reviewSig && pane.firstChild) return;
  reviewSig = sig;

  if (error) {
    pane.replaceChildren(
      card('Session Review', [
        h('div', { class: 'diff-empty', text: error }),
        h('button', { class: 'btn small', type: 'button', text: 'Retry', onclick: () => refreshSessionDiff() }),
      ]),
    );
    return;
  }
  if (!data) {
    pane.replaceChildren(card('Session Review', [h('div', { class: 'diff-empty', text: 'Loading session diff…' })]));
    return;
  }

  const files = data.files || [];
  const head = h('div', { class: 'card-head' }, [
    h('h3', { text: 'Session Review' }),
    h('span', { class: 'meta', text: data.stat || '' }),
    h('button', {
      class: 'btn small ghost',
      type: 'button',
      text: 'Refresh',
      onclick: () => refreshSessionDiff(),
    }),
  ]);

  const fileList = files.length
    ? h('div', { class: 'list review-files' }, files.map((file) =>
        h('div', { class: 'item' }, [
          h('i', { class: `dot-status ${file.status === 'deleted' ? 'err' : file.status === 'added' ? 'merged' : 'waiting'}` }),
          h('div', { class: 'stack' }, [
            h('span', { class: 'title', text: file.path }),
            h('span', { class: 'sub', text: `${file.status || 'modified'} · ${data.source === 'git_tree' ? 'session git tree' : 'file checkpoints'}` }),
          ]),
          h('span', { class: 'meta' }, [
            h('span', { class: 'add', text: `+${file.added}` }),
            ' ',
            h('span', { class: 'del', text: `−${file.removed}` }),
          ]),
        ]),
      ))
    : h('div', { class: 'empty', text: 'No workspace changes recorded in this session yet.' });

  pane.replaceChildren(
    h('div', { class: 'card' }, [head, fileList]),
    data.diff
      ? h('div', { class: 'card' }, [
          h('div', { class: 'card-head' }, [h('h3', { text: 'Total Diff' })]),
          h('div', { class: 'review-diff', html: renderDiff(data.diff) }),
        ])
      : h('div', { class: 'card' }, [h('div', { class: 'diff-empty', text: 'Nothing to review.' })]),
  );
}

async function refreshSessionDiff() {
  const epoch = ++state.sessionDiffEpoch;
  try {
    const diff = await api.sessionDiff();
    if (epoch !== state.sessionDiffEpoch) return;
    state.sessionDiff = diff;
    state.sessionDiffError = null;
  } catch (error) {
    if (epoch !== state.sessionDiffEpoch) return;
    state.sessionDiffError =
      error.status === 409 ? 'A turn is in progress; the review panel refreshes when it finishes.' : error.message;
  }
  renderReviewPane(true);
}

function renderOptimizeModal() {
  const body = $('#optimize-modal-body');
  if (!body) return;
  const data = state.optimize;
  if (!data) {
    body.replaceChildren(emptyCard('Loading…', 'Collecting orchestrator telemetry.'));
    return;
  }
  const metrics = data.metrics || {};
  const tuning = data.tuning || {};
  const guardrails = data.guardrails || {};

  body.replaceChildren(
    card('Orchestrator Telemetry', [
      h('div', { class: 'stat-grid' }, [
        stat(String(metrics.turns ?? 0), 'turns'),
        stat(String(metrics.mode_switches ?? 0), 'switches'),
        stat(String(metrics.step_rollbacks ?? 0), 'step rollbacks'),
        stat(String(metrics.failure_rollbacks ?? 0), 'failure rollbacks'),
      ]),
      h('dl', { class: 'kv' }, [
        h('dt', { text: 'tokens' }),
        h('dd', { text: formatCount(metrics.total_tokens ?? 0) }),
        h('dt', { text: 'max steps' }),
        h('dd', { text: String(guardrails.max_steps ?? '—') }),
        h('dt', { text: 'failure threshold' }),
        h('dd', { text: String(guardrails.max_consecutive_failures ?? '—') }),
        h('dt', { text: 'suggested steps' }),
        h('dd', { text: String(tuning.suggested_max_steps ?? '—') }),
      ]),
    ]),
    card(
      '/refine-prompt patch',
      data.refine_prompt_patch
        ? h('pre', { class: 'pre', text: data.refine_prompt_patch })
        : h('div', { class: 'empty', text: 'No evidence-backed rules to add yet.' }),
      [
        data.refine_prompt_patch
          ? h('button', {
              class: 'icon-btn small',
              type: 'button',
              title: 'Copy patch',
              'aria-label': 'Copy patch',
              html: ICON.copy,
              onclick: () => {
                navigator.clipboard?.writeText(data.refine_prompt_patch);
                toast('Patch copied', 'ok');
              },
            })
          : null,
      ],
    ),
    card(
      'Playbook',
      data.playbook?.active
        ? h('div', { class: 'stack' }, [
            h('div', { class: 'sub', text: `v${data.playbook.active.version} · ${data.playbook.active.summary}` }),
            ...(data.playbook.active.lessons || []).map((lesson) => h('div', { class: 'reason', text: lesson })),
          ])
        : h('div', { class: 'empty', text: 'No playbook version recorded yet.' }),
      [h('span', { class: 'meta', text: `${data.playbook?.versions ?? 0} versions` })],
    ),
  );
}

// --------------------------------------------------------------------- chat

const canvas = $('#canvas');

function stickToBottom() {
  return canvas.scrollHeight - canvas.scrollTop - canvas.clientHeight < 48;
}

const jumpLatest = $('#jump-latest');
let pinned = true;

function syncFollow(follow) {
  pinned = follow;
  jumpLatest.hidden = follow;
}

function scrollToBottom() {
  syncFollow(true);
  canvas.scrollTop = canvas.scrollHeight;
}

function pinToBottom() {
  if (pinned) scrollToBottom();
  else if (stickToBottom()) syncFollow(true);
}

canvas.addEventListener('scroll', () => syncFollow(stickToBottom()), { passive: true });
jumpLatest.addEventListener('click', scrollToBottom);
document.addEventListener('keydown', event => {
  if (event.ctrlKey && event.key === 'End' && !pinned &&
      !event.target.closest('input, textarea, [contenteditable], [role="dialog"]')) {
    event.preventDefault();
    scrollToBottom();
  }
});
new ResizeObserver(pinToBottom).observe($('#transcript'));

// Keep the clicked disclosure under the pointer when its content grows.
canvas.addEventListener('click', event => {
  if (event.target.closest('summary, .tool-head')) {
    pinned = false;
    requestAnimationFrame(() => syncFollow(stickToBottom()));
  }
});

const answerSources = new WeakMap();

async function copyText(button, text) {
  if (!text || button.disabled) return;
  const label = button.textContent;
  try {
    await navigator.clipboard.writeText(text);
    button.textContent = 'Copied';
    button.disabled = true;
    setTimeout(() => {
      button.disabled = false;
      button.textContent = label;
    }, 1300);
  } catch {
    toast('Clipboard unavailable. Select the text to copy it manually.', 'error');
  }
}

document.addEventListener('click', event => {
  const button = event.target.closest('.copy-code');
  if (button) copyText(button, button.closest('.code-block').querySelector('pre code').textContent);
});

function appendUserMessage(text, images = []) {
  $('#hero')?.remove();
  const children = [];
  if (images.length) {
    children.push(
      h('div', { class: 'msg-images' }, images.map((img) =>
        h('img', {
          class: 'msg-image',
          src: img.previewUrl || `data:${img.media_type};base64,${img.data}`,
          alt: img.name || 'attached image',
        }),
      )),
    );
  }
  if (text) children.push(h('div', { class: 'bubble', text }));
  const msgEl = h('div', { class: 'msg user' }, children);
  $('#transcript').append(msgEl);
  scrollToBottom();
  return msgEl;
}

// Reusing a prompt is a local edit. Never replace unsent work or submit it.
function stagePrompt(text) {
  if (!text) return;
  input.value = input.value ? input.value + '\n\n' + text : text;
  input.setSelectionRange(input.value.length, input.value.length);
  hideSlashMenu();
  autosize();
  input.focus();
  input.scrollTop = input.scrollHeight;
}

function attachPromptActions(msgEl, nodeId) {
  if (!msgEl) return;
  const existing = $('.msg-actions', msgEl);
  if (existing && (!nodeId || $('.danger', existing))) return;
  existing?.remove();
  const prompt = $('.bubble', msgEl)?.textContent;
  msgEl.append(
    h('div', { class: 'msg-actions' }, [
      prompt && h('button', {
        class: 'msg-act-btn reuse', type: 'button', text: 'Reuse',
        title: 'Add the original text to your draft',
        onclick: () => stagePrompt(prompt),
      }),
      nodeId && prompt && h('button', {
        class: 'msg-act-btn retry', type: 'button', text: 'Retry in fork',
        title: 'Edit this text in a new chat before this turn. Workspace files stay as they are.',
        onclick: () => retryInFork(nodeId),
      }),
      nodeId && h('button', {
        class: 'msg-act-btn danger',
        type: 'button',
        title: 'Revert conversation and workspace files back before this turn',
        text: 'Revert',
        onclick: () => revertToTurn({ node_id: nodeId }),
      }),
    ]),
  );
}

function attachAnswerActions(turnEl, meta) {
  const targetNodeId = meta?.reply_node_id;
  // Scope Copy/Fork to the last top-level answer, excluding child logs and tool output.
  const answer = $$(':scope > .turn-block.md', turnEl).at(-1);
  const raw = answerSources.get(answer);
  const hasAnswer = Boolean(raw?.trim());
  const context = meta?.context;
  if (!hasAnswer && !context?.files?.length && !context?.suggestion) return;
  let actions = $(':scope > .turn-actions', turnEl);
  if (!actions) {
    if (hasAnswer) {
      actions = h('div', { class: 'turn-actions' }, [
        h('button', {
          type: 'button', class: 'msg-act-btn copy-answer', text: 'Copy',
          title: 'Copy reply as Markdown',
          onclick: event => copyText(event.currentTarget, raw),
        }),
      ]);
      answer.after(actions);
      const details = actions.nextElementSibling;
      if (details?.classList.contains('reply-details')) actions.append(details);
    } else {
      actions = h('div', { class: 'turn-actions' });
      const details = $(':scope > .reply-details', turnEl);
      turnEl.append(actions);
      if (details) actions.append(details);
    }
  }
  if (hasAnswer && targetNodeId && !$('.fork-answer', actions)) {
    const fork = h('button', {
      class: 'msg-act-btn fork-answer', type: 'button', text: 'Fork',
      title: 'Start a separate session from this answer',
      onclick: () => forkCloneSession(targetNodeId),
    });
    actions.insertBefore(fork, $('.reply-details', actions));
  }
  if (!context || actions.dataset.context) return;
  actions.dataset.context = 'true';
  if (context.files?.length) {
    let details = $('.reply-details', actions);
    if (!details) {
      details = answerDetails([]);
      actions.append(details);
    }
    details.append(h('div', { class: 'turn-files' }, [
      h('strong', { text: 'Recent file operations' }),
      ...context.files.map(file => h('code', { text: file })),
    ]));
  }
  if (context.suggestion) {
    const [label, prompt] = context.suggestion;
    actions.insertBefore(h('button', {
      type: 'button', class: 'msg-act-btn suggest', text: label,
      title: prompt, onclick: () => stagePrompt(prompt),
    }), $('.reply-details', actions));
  }
}

function createTurn() {
  const pending = h('div', { class: 'turn-pending' }, [
    h('i', { class: 'thinking-dot' }),
    h('span', { text: 'Thinking…' }),
  ]);
  const el = h('div', { class: 'turn' }, [pending]);
  $('#transcript').append(el);
  return { el, thinking: null, thinkings: [], text: null, tools: new Map(), usage: null, pending };
}

function clearTurnPending(turn) {
  if (!turn?.pending) return;
  turn.pending.remove();
  turn.pending = null;
}

function formatDurationSec(ms) {
  const safe = Math.max(0, Number(ms) || 0);
  return safe < 10_000 ? `${(safe / 1000).toFixed(1)}s` : `${Math.round(safe / 1000)}s`;
}

function thinkingExcerpt(text, mode = 'tail') {
  const lines = String(text || '')
    .split(/\r?\n/)
    .map((line) => line.replace(/\s+/g, ' ').trim())
    .filter(Boolean);
  if (!lines.length) return '';
  return mode === 'head' ? lines[0] : lines[lines.length - 1];
}

function finalizeThinkingBlock(block) {
  if (!block || block.done) return;
  block.done = true;
  if (block.timer) {
    clearInterval(block.timer);
    block.timer = 0;
  }
  block.el.classList.remove('streaming');
  if (block.redacted) return;
  const elapsed = formatDurationSec(Date.now() - block.startedAt);
  if (block.title) block.title.textContent = 'Thought';
  if (block.preview) {
    block.preview.textContent = thinkingExcerpt(block.raw, 'head');
    block.preview.scrollLeft = 0;
  }
  if (block.meta) block.meta.textContent = `${elapsed} · ${block.raw.length} chars`;
  if (!block.touched && block.el.tagName === 'DETAILS') {
    block.el.open = false;
  }
}

function splitStableMarkdown(text) {
  const lines = String(text ?? '').split('\n');
  let fence = null;
  let splitOffset = 0;
  let offset = 0;
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const nextOffset = offset + line.length + (i < lines.length - 1 ? 1 : 0);
    const fenceMatch = /^\s*(```+|~~~+)/.exec(line);
    if (fenceMatch) {
      const marker = fenceMatch[1][0];
      if (!fence) fence = marker;
      else if (fence === marker && /^\s*(?:`{3,}|~{3,})\s*$/.test(line)) fence = null;
    } else if (!fence && line.trim() === '' && i < lines.length - 1) {
      splitOffset = nextOffset;
    }
    offset = nextOffset;
  }
  return {
    stable: text.slice(0, splitOffset),
    tail: text.slice(splitOffset),
  };
}

function flushMarkdown(block, finalize = false) {
  if (!block) return;
  const pending = block.raw.slice(block.committedLen);
  if (!finalize) {
    const { stable, tail } = splitStableMarkdown(pending);
    if (stable) {
      block.el.insertBefore(h('div', { class: 'md-chunk', html: renderMarkdown(stable) }), block.tailEl);
      block.committedLen += stable.length;
    }
    block.tailEl.innerHTML = renderMarkdown(tail);
    return;
  }
  block.tailEl.innerHTML = renderMarkdown(pending);
  block.tailEl.classList.remove('caret-blink');
  block.el.classList.remove('caret-blink');
}

function scheduleMarkdown(block) {
  block.dirty = true;
  if (block.frame) return;
  block.frame = requestAnimationFrame(() => {
    block.frame = 0;
    if (!block.dirty) return;
    block.dirty = false;
    flushMarkdown(block, false);
    pinToBottom();
  });
}

function insertBeforeFinalAnswer(turnEl, node) {
  const answers = $$(':scope > .turn-block.md', turnEl);
  const lastAnswer = answers[answers.length - 1];
  if (lastAnswer) turnEl.insertBefore(node, lastAnswer);
  else turnEl.append(node);
}

function finalizeStreamingText(turn) {
  if (!turn?.text) return;
  if (turn.text.frame) {
    cancelAnimationFrame(turn.text.frame);
    turn.text.frame = 0;
  }
  turn.text.dirty = false;
  flushMarkdown(turn.text, true);
  answerSources.set(turn.text.el, turn.text.raw);
  turn.text = null;
}

function appendThinking(turn, delta) {
  clearTurnPending(turn);
  finalizeStreamingText(turn);
  let block = turn.thinking;
  if (!block || block.done || block.el !== turn.el.lastElementChild) {
    const pre = h('pre');
    const title = h('span', { class: 'thinking-title', text: 'Thinking…' });
    const preview = h('span', { class: 'thinking-preview' });
    const meta = h('span', { class: 'meta', text: '0.0s' });
    const summary = h('summary', {}, [h('i', { class: 'thinking-dot' }), title, preview, meta]);
    const details = h('details', { class: 'thinking streaming', open: false }, [
      summary,
      pre,
    ]);
    summary.addEventListener('click', () => {
      block.touched = true;
    });
    turn.el.append(details);
    const startedAt = Date.now();
    block = {
      el: details,
      pre,
      title,
      preview,
      meta,
      raw: '',
      touched: false,
      startedAt,
      done: false,
      timer: 0,
    };
    block.timer = window.setInterval(() => {
      if (block.done) return;
      const elapsed = formatDurationSec(Date.now() - block.startedAt);
      block.meta.textContent = block.raw.length ? `${elapsed} · ${block.raw.length} chars` : elapsed;
    }, 250);
    turn.thinkings.push(block);
    turn.thinking = block;
  }
  block.raw += delta;
  block.pre.textContent = block.raw;
  if (block.el.open) {
    block.pre.scrollTop = block.pre.scrollHeight;
  }
  block.preview.textContent = thinkingExcerpt(block.raw, 'tail');
  block.preview.scrollLeft = block.preview.scrollWidth;
  const elapsed = formatDurationSec(Date.now() - block.startedAt);
  block.meta.textContent = `${elapsed} · ${block.raw.length} chars`;
  pinToBottom();
}

function appendThinkingRedacted(turn, label = 'Thought · summary omitted by provider', { beforeAnswer = false } = {}) {
  clearTurnPending(turn);
  finalizeStreamingText(turn);
  finalizeThinkingBlock(turn.thinking);
  if (beforeAnswer) {
    if (turn.el.querySelector(':scope > .thinking.redacted')) return;
  } else if (turn.el.lastElementChild?.classList?.contains('redacted')) {
    return;
  }
  const el = h('div', { class: 'thinking redacted' }, [
    h('i', { class: 'thinking-dot static' }),
    h('span', { class: 'thinking-title', text: label }),
  ]);
  if (beforeAnswer) insertBeforeFinalAnswer(turn.el, el);
  else turn.el.append(el);
  const block = { el, redacted: true, done: true };
  turn.thinkings.push(block);
  turn.thinking = block;
  pinToBottom();
}

function appendText(turn, delta) {
  clearTurnPending(turn);
  finalizeThinkingBlock(turn.thinking);
  let block = turn.text;
  if (!block || block.el !== turn.el.lastElementChild) {
    finalizeStreamingText(turn);
    const tailEl = h('div', { class: 'md-tail caret-blink' });
    const el = h('div', { class: 'turn-block md' }, [tailEl]);
    turn.el.append(el);
    block = { el, tailEl, raw: '', committedLen: 0, dirty: false, frame: 0 };
    turn.text = block;
  }
  block.raw += delta;
  scheduleMarkdown(block);
}

function populateToolResult(entry, event) {
  if (entry.liveEl) {
    entry.liveEl.remove();
    entry.liveEl = null;
    entry.liveSection?.remove();
    entry.liveSection = null;
    entry.liveText = '';
  }
  entry.card.dataset.state = event.is_error ? 'error' : 'ok';
  entry.summary.textContent = event.summary || event.name;
  entry.meta.textContent = formatBytes(event.bytes);
  if (event.preview) {
    entry.body.append(
      h('div', { class: 'tool-section' }, [
        h('div', { class: 'label', text: event.is_error ? 'error' : 'result' }),
        h('pre', { text: event.preview }),
      ]),
    );
  }
  if (event.diff) {
    entry.body.append(
      h('div', { class: 'tool-section' }, [
        h('div', { class: 'label', text: 'diff' }),
        h('div', { html: renderDiff(event.diff) }),
      ]),
    );
    entry.body.hidden = false;
  } else if (event.is_error) {
    entry.body.hidden = false;
  }
  entry.head.setAttribute('aria-expanded', String(!entry.body.hidden));
}

function createToolCard(event, state = 'running') {
  const meta = h('span', { class: 'meta', text: event.bytes ? formatBytes(event.bytes) : '' });
  const summary = h('span', { class: 'summary', text: event.summary || event.name });
  const body = h('div', { class: 'tool-body', hidden: true }, [
    h('div', { class: 'tool-section' }, [
      h('div', { class: 'label', text: 'arguments' }),
      h('pre', { text: formatArguments(event.arguments) }),
    ]),
  ]);
  const head = h('button', {
    class: 'tool-head',
    type: 'button',
    'aria-expanded': 'false',
  }, [
    h('i', { class: 'status' }),
    h('span', { class: 'name', text: event.name }),
    summary,
    meta,
  ]);
  head.addEventListener('click', () => {
    body.hidden = !body.hidden;
    head.setAttribute('aria-expanded', String(!body.hidden));
  });
  const cardEl = h('div', { class: 'tool', 'data-state': state }, [head, body]);
  const entry = { card: cardEl, head, body, meta, summary };
  if (state !== 'running') populateToolResult(entry, event);
  return entry;
}

// Consecutive calls share one disclosure, bounded by prose, plans and handoffs.
// Keep each original card so diffs, arguments and streamed output stay inspectable.
function appendToolRow(parent, entry) {
  let group = parent.lastElementChild;
  if (!group?.classList.contains('activity')) {
    group = h('details', { class: 'activity' }, [h('summary'), h('div', {class:'activity-list'})]);
    group.counts = { total: 0, running: 0, failed: 0, stopped: 0 };
    parent.append(group);
  }
  entry.group = group;
  group.lastElementChild.append(entry.card);
  group.counts.total++;
  updateActivity(entry);
}

function updateActivity(entry) {
  if (!entry.group) return;
  const { counts, firstElementChild: header } = entry.group;
  const key = entry.card.dataset.state === 'error' ? 'failed' : entry.card.dataset.state;
  if (entry.counted) counts[entry.counted]--;
  entry.counted = key === 'ok' ? null : key;
  if (entry.counted) counts[entry.counted]++;
  const label = counts.running ? 'Running ' + counts.running + ' of ' + counts.total :
    counts.total === 1 ? '1 tool call' : counts.total + ' tool calls';
  header.classList.toggle('failed', counts.failed > 0);
  header.replaceChildren(h('span', { text: label + (counts.failed ? ' · ' + counts.failed + ' failed' : '') + (counts.stopped ? ' · ' + counts.stopped + ' stopped' : '') }),
    h('span', { class: 'activity-hint', text: entry.summary.textContent }));
}

function answerDetails(parts) {
  return h('details', { class: 'reply-details' }, [
    h('summary', { text: 'Response details' }), h('div', { class: 'turn-foot' }, parts),
  ]);
}

function appendToolStart(turn, event) {
  clearTurnPending(turn);
  finalizeStreamingText(turn);
  finalizeThinkingBlock(turn.thinking);
  const entry = createToolCard(event, 'running');
  appendToolRow(turn.el, entry);
  turn.tools.set(event.id, entry);

  if (event.name === 'exit_plan_mode') appendPlanCard(turn, event);
  pinToBottom();
}

function appendToolOutput(turn, event) {
  let entry = turn.tools.get(event.id);
  if (!entry) return;
  if (!entry.liveEl) {
    const pre = h('pre', { class: 'tool-live' });
    const section = h('div', { class: 'tool-section' }, [
      h('div', { class: 'label', text: 'live output' }),
      pre,
    ]);
    entry.body.append(section);
    entry.body.hidden = false;
    entry.head.setAttribute('aria-expanded', 'true');
    entry.liveEl = pre;
    entry.liveSection = section;
    entry.liveText = '';
  }
  entry.liveText += event.chunk || '';
  if (entry.liveText.length > 8192) {
    entry.liveText = entry.liveText.slice(-8192);
  }
  entry.liveEl.textContent = entry.liveText;
  entry.liveEl.scrollTop = entry.liveEl.scrollHeight;
  pinToBottom();
}

function appendToolFinished(turn, event) {
  let entry = turn.tools.get(event.id);
  if (!entry) {
    appendToolStart(turn, { ...event, arguments: {} });
    entry = turn.tools.get(event.id);
  }
  populateToolResult(entry, event);
  updateActivity(entry);
  pinToBottom();
}

function childGroup(item, children = [], open = false) {
  const body = h('div', { class: 'subagent-body' }, children);
  const label = h('span', { class: 'summary' });
  const details = h('details', { class: 'subagent', open }, [
    h('summary', {}, [h('span', { class: 'badge run', text: 'subagent' }), label]),
    body,
    h('button', {
      class: 'btn small', type: 'button', text: 'Continue subagent',
      onclick: () => continueSubagent(item.id),
    }),
  ]);
  const sub = {
    el: body,
    details,
    tools: new Map(),
    thinking: null,
    thinkings: [],
    pending: null,
    nested: true,
    label,
    role: item.role,
    id: item.id,
  };
  updateChildLabel(sub, item);
  state.children.set(item.id, sub);
  return sub;
}

function updateChildLabel(sub, event) {
  const model = event.model ? ` · ${event.model}${event.reasoning_effort ? ` (${event.reasoning_effort})` : ''}` : '';
  sub.label.textContent = `${sub.role || 'agent'}${model} · ${sub.id}`;
}

/** Render a child subagent's streamed events inside its own collapsible group. */
function appendSubagentEvent(turn, event) {
  clearTurnPending(turn);
  let sub = state.children.get(event.id);
  if (!sub) {
    sub = childGroup(event, [], true);
    turn.el.append(sub.details);
  }
  if (turn !== sub) (turn.children ??= new Set()).add(sub);
  handleTurnEvent(sub, event.event || {});
  pinToBottom();
}

function appendPlanCard(turn, event, readonly = false) {
  const plan = event.arguments?.plan ?? '';
  const headChildren = [
    h('span', { class: 'badge warn', text: 'plan' }),
    h('span', { class: 'spacer' }),
  ];
  if (!readonly) {
    headChildren.push(
      h('button', {
        class: 'btn small primary',
        type: 'button',
        text: 'Approve & execute',
        onclick: () => approvePlan(),
      }),
    );
  }
  const cardEl = h('div', { class: 'plan-card' }, [
    h('div', { class: 'plan-head' }, headChildren),
    h('div', { class: 'plan-body' }, [h('div', { class: 'md', html: renderMarkdown(plan) })]),
  ]);
  const target = turn.el || turn;
  target.append(cardEl);
  if (turn.el) pinToBottom();
}

function stopRendering(turn, seen = new Set()) {
  if (!turn || seen.has(turn)) return;
  seen.add(turn);
  clearTurnPending(turn);
  finalizeStreamingText(turn);
  for (const block of turn.thinkings || []) finalizeThinkingBlock(block);
  for (const entry of turn.tools.values()) {
    if (entry.card.dataset.state !== 'running') continue;
    entry.card.dataset.state = 'stopped';
    entry.meta.textContent = 'Stopped';
    updateActivity(entry);
  }
  for (const child of turn.children || []) stopRendering(child, seen);
}

function appendTurnError(turn, message) {
  turn.ended = true;
  stopRendering(turn);
  turn.el.querySelectorAll('.caret-blink').forEach((el) => el.classList.remove('caret-blink'));
  turn.el.append(h('div', { class: 'msg error' }, [h('div', { class: 'bubble', text: message })]));
  pinToBottom();
}

function finalizeTurn(turn, event) {
  turn.ended = true;
  stopRendering(turn);
  turn.el.querySelectorAll('.caret-blink').forEach((el) => el.classList.remove('caret-blink'));
  const usage = turn.usage;
  const reasoningTokens = Number(usage?.reasoning_tokens || 0);
  if (reasoningTokens > 0 && (turn.thinkings || []).length === 0) {
    appendThinkingRedacted(
      turn,
      `Thought · ${formatCount(reasoningTokens)} reasoning tokens (summary omitted by provider)`,
      { beforeAnswer: true },
    );
  }
  const foot = [h('span', { text: `stop: ${event.stop_reason}` })];
  if (event.model) {
    const label = event.reasoning_effort
      ? `${event.model} (${event.reasoning_effort})`
      : event.model;
    foot.push(h('span', { class: 'meta', text: label }));
  }
  if (usage) {
    const tokenParts = [
      `${formatCount(usage.input_tokens)} in`,
      `${formatCount(usage.output_tokens)} out`,
    ];
    if (reasoningTokens > 0) {
      tokenParts.push(`${formatCount(reasoningTokens)} think`);
    }
    foot.push(h('span', { text: tokenParts.join(' · ') }));
    const elapsed = Number(usage.elapsed_ms || 0);
    const output = Number(usage.output_tokens || 0);
    if (elapsed > 0 && output > 0) {
      foot.push(h('span', { text: `${(output / (elapsed / 1000)).toFixed(1)} tok/s` }));
    }
    const rate = cacheHitRate(usage);
    if (rate !== null) {
      foot.push(h('span', { text: `cache ${Math.round(rate * 100)}%` }));
    }
  }
  turn.el.append(answerDetails(foot));
  if (!turn.nested) attachAnswerActions(turn.el);
  pinToBottom();
  if (turn.nested) {
    if (event.model) updateChildLabel(turn, event);
    return;
  }
  // The log itself is silent on rebuild; say one line about the turn instead of
  // making the screen reader walk the whole transcript again.
  const live = $('#sr-live');
  if (live) {
    const body = $$(':scope > .turn-block.md', turn.el).at(-1)?.textContent?.trim() || '';
    const head = body.length > 140 ? `${body.slice(0, 140)}…` : body;
    live.textContent = head ? `Reply ready. ${head}` : `Turn finished: ${event.stop_reason}.`;
  }
}

function renderTranscript(items) {
  state.children.clear();
  state.remoteTurn = null;
  if (!items || !items.length) {
    showHero();
    return;
  }
  const nodes = [];
  const turns = state.sessions.turns || [];
  let userTurnIdx = 0;
  let currentTurnMeta = null;
  let turn = null;
  for (const item of items) {
    if (item.type === 'user' || item.type === 'notification') {
      if (turn) {
        attachAnswerActions(turn, currentTurnMeta);
      }
      turn = null;
      const notice = item.type === 'notification';
      currentTurnMeta = notice ? null : turns[userTurnIdx++] || null;
      const msgEl = h('div', { class: notice ? 'msg notice' : 'msg user' }, [h('div', { class: 'bubble', text: item.text })]);
      if (!notice) {
        attachPromptActions(msgEl, currentTurnMeta?.node_id);
      }
      nodes.push(msgEl);
      continue;
    }
    if (!turn) {
      turn = h('div', { class: 'turn' });
      nodes.push(turn);
    }
    if (item.type === 'thinking') {
      if (item.redacted || !item.text) {
        turn.append(
          h('div', { class: 'thinking redacted' }, [
            h('i', { class: 'thinking-dot static' }),
            h('span', { class: 'thinking-title', text: 'Thought · summary omitted by provider' }),
          ]),
        );
      } else {
        const details = h('details', { class: 'thinking', open: false }, [
          h('summary', {}, [
            h('i', { class: 'thinking-dot static' }),
            h('span', { class: 'thinking-title', text: 'Thought' }),
            h('span', { class: 'thinking-preview', text: thinkingExcerpt(item.text, 'head') }),
            h('span', { class: 'meta', text: `${item.text.length} chars` }),
          ]),
          h('pre', { text: item.text }),
        ]);
        turn.append(details);
      }
    } else if (item.type === 'assistant') {
      const reply = h('div', { class: 'turn-block md', html: renderMarkdown(item.text) });
      answerSources.set(reply, item.text);
      turn.append(reply);
    } else if (item.type === 'turn_footer') {
      turn.append(answerDetails([h('span', { class: 'meta', text: item.text })]));
    } else if (item.type === 'subagent') {
      const childNodes = (item.items || []).map((sub) => {
        if (sub.type === 'assistant') {
          return h('div', { class: 'turn-block md', html: renderMarkdown(sub.text) });
        }
        if (sub.type === 'thinking') {
          return sub.redacted || !sub.text
            ? h('div', { class: 'meta', text: 'Thought (summary omitted by provider)' })
            : h('pre', { text: sub.text });
        }
        if (sub.type === 'tool') {
          // Historical tool calls inside a subagent group render as full
          // tool cards (diff / error state), exactly like top-level tools.
          return createToolCard(sub, sub.is_error ? 'error' : 'ok').card;
        }
        return h('div', { class: 'meta', text: sub.preview || sub.summary || sub.name || sub.text || '' });
      });
      turn.append(childGroup(item, childNodes).details);
    } else if (item.type === 'tool') {
      const entry = createToolCard(item, item.is_error ? 'error' : 'ok');
      appendToolRow(turn, entry);
      if (item.name === 'exit_plan_mode' && item.arguments?.plan) {
        appendPlanCard(turn, item, true);
      }
    }
  }
  if (turn) {
    attachAnswerActions(turn, currentTurnMeta);
  }
  $('#transcript').replaceChildren(...nodes);
  scrollToBottom();
}

function handleTurnEvent(turn, event) {
  switch (event.type) {
    case 'thinking':
      appendThinking(turn, event.text);
      break;
    case 'thinking_redacted':
      appendThinkingRedacted(turn);
      break;
    case 'text':
      appendText(turn, event.text);
      break;
    case 'tool_started':
      appendToolStart(turn, event);
      if (event.name === 'Swarm' || event.name === 'Subagent') refreshSwarm();
      break;
    case 'tool_output':
      appendToolOutput(turn, event);
      break;
    case 'tool_finished':
      appendToolFinished(turn, event);
      if (event.name === 'Swarm' || event.name === 'Subagent') refreshSwarm();
      break;
    case 'subagent':
      appendSubagentEvent(turn, event);
      break;
    case 'watchdog': {
      const { stage, message, details = [] } = event.report;
      if (stage !== 'waiting') {
        finalizeThinkingBlock(turn.thinking);
        clearTurnPending(turn);
      }
      if (!turn.watchdog) {
        turn.watchdog = h('details', { class: 'watchdog reply-details' }, [
          h('summary', { 'aria-live': 'polite' }),
        ]);
      }
      const notice = turn.watchdog;
      const summary = notice.firstElementChild;
      notice.dataset.stage = stage;
      if (summary.textContent && notice.dataset.hasDetails !== 'true') {
        notice.append(h('div', { class: 'watchdog-step', text: summary.textContent }));
      }
      summary.textContent = message;
      notice.dataset.hasDetails = String(details.length > 0);
      if (details.length) {
        notice.append(h('div', { class: 'watchdog-step' }, [
          h('strong', { text: message }),
          ...details.map(text => h('div', { text })),
        ]));
      }
      turn.el.append(notice);
      if (stage === 'paused' && !turn.nested) {
        turn.el.append(h('div', { class: 'watchdog' }, [
          h('button', {
            type: 'button', class: 'btn small', text: 'Draft retry',
            onclick: () => stagePrompt('Continue from the verified results. Check what already ran before taking a new step.'),
          }),
          h('button', {
            type: 'button', class: 'btn small', text: 'Give guidance',
            onclick: () => input.focus(),
          }),
        ]));
      }
      pinToBottom();
      break;
    }
    case 'routing':
      appendRoute(turn, event.route);
      break;
    case 'mode':
      if (turn.nested) break;
      if (state.status) state.status.mode = event.mode;
      renderTitlebar();
      break;
    case 'usage':
      turn.usage = event;
      if (turn.nested) break;
      state.lastUsage = event;
      renderTitlebar();
      break;
    case 'done':
      finalizeTurn(turn, event);
      break;
    case 'error':
      appendTurnError(turn, event.message);
      if (!turn.nested) toast(event.message, 'error');
      break;
    default:
      break;
  }
}

function handleGlobalEvent(payload) {
  const seq = Number(payload?.seq || 0);
  if (seq && seq <= state.lastEventSeq) return;
  if (seq) state.lastEventSeq = seq;
  if (payload.session_id && payload.session_id !== (state.hydratedSessionId || state.status?.session_id)) return;
  if (payload.kind === 'status') {
    state.status = { ...(state.status || {}), ...payload, busy: payload.busy ?? state.status?.busy };
    renderTitlebar();
    renderVault();
    return;
  }
  if (payload.kind === 'swarm') {
    refreshSwarm();
    return;
  }
  if (payload.kind === 'daemon_turn') {
    if (payload.daemon_seq <= state.daemonSeq || state.activeTurn) return;
    state.daemonSeq = payload.daemon_seq;
  }
  if (['turn', 'daemon_turn'].includes(payload.kind) && payload.event?.type === 'subagent') {
    const child = state.children.get(payload.event.id);
    appendSubagentEvent(child || state.activeTurn || state.remoteTurn || createTurn(), payload.event);
    return;
  }
  if (payload.kind === 'background_notice') {
    state.remoteTurn = createTurn();
    state.remoteTurn.el.append(
      h('div', { class: 'msg notice' }, [
        h('div', {
          class: 'bubble',
          text: `${payload.subagent_id} ${payload.ok ? 'finished' : 'failed'} · waking parent agent`,
        }),
      ]),
    );
    return;
  }
  if (payload.kind === 'background_turn') {
    const turn = state.remoteTurn || createTurn();
    state.remoteTurn = turn;
    handleTurnEvent(turn, payload.event || {});
    if (['done', 'error'].includes(payload.event?.type)) {
      state.remoteTurn = null;
      refreshStatus();
      refreshSessions(true);
      if (state.tab === 'review') refreshSessionDiff();
      refreshSwarm();
    }
    return;
  }
  if (payload.kind === 'turn') {
    const turn = state.activeTurn || state.remoteTurn || createTurn();
    if (!state.activeTurn) state.remoteTurn = turn;
    handleTurnEvent(turn, payload.event || {});
    if (!state.activeTurn && ['done', 'error'].includes(payload.event?.type)) {
      state.remoteTurn = null;
    }
    return;
  }
  if (payload.kind === 'daemon_turn') {
    if (state.activeTurn) return;
    const turn = state.remoteTurn || createTurn();
    state.remoteTurn = turn;
    handleTurnEvent(turn, payload.event || {});
    if (['done', 'error'].includes(payload.event?.type)) {
      state.remoteTurn = null;
      refreshStatus();
      refreshSessions(true);
      if (state.tab === 'review') refreshSessionDiff();
    }
  }
}

function connectGlobalEvents() {
  state.eventSource?.close();
  const source = new EventSource(`/api/events?since=${state.lastEventSeq ? state.lastEventSeq + 1 : 0}`);
  state.eventSource = source;
  source.onmessage = (message) => {
    try {
      handleGlobalEvent(JSON.parse(message.data));
    } catch (error) {
      console.warn('ignoring malformed global event', message.data, error);
    }
  };
  source.onerror = () => {
    source.close();
    if (state.eventSource === source) {
      setTimeout(connectGlobalEvents, 1000);
    }
  };
}

async function sendMessage(text, images = []) {
  if (modelChanges) await modelWrite;
  const interrupt = state.busy || state.status?.busy === true;
  const epoch = ++state.turnEpoch;
  clearTimeout(state.cancelFallback);
  state.cancelFallback = 0;
  if (interrupt) {
    if (state.abortController) {
      state.abortController.abort();
      state.abortController = null;
    }
    if (state.activeTurn) {
      stopRendering(state.activeTurn);
      state.activeTurn.el.querySelectorAll('.caret-blink').forEach((el) => el.classList.remove('caret-blink'));
      state.activeTurn = null;
    }
  }
  const previousNode = state.sessions.turns?.at(-1)?.node_id;
  state.busy = true;
  const controller = new AbortController();
  state.abortController = controller;
  renderTitlebar();
  const msgEl = appendUserMessage(text.replace(/^\/route\s+\S+\s+/, ''), images);
  attachPromptActions(msgEl);
  const turn = createTurn();
  state.activeTurn = turn;
  if (interrupt) toast('Interrupting the active turn and inserting your message…', 'info');
  try {
    await streamTurn(
      text,
      (event) => {
        if (event.daemon_seq != null) state.daemonSeq = Math.max(state.daemonSeq, event.daemon_seq);
        if (epoch === state.turnEpoch) handleTurnEvent(turn, event);
      },
      controller.signal,
      interrupt,
      images,
    );
    if (epoch === state.turnEpoch && !turn.ended) {
      appendTurnError(turn, 'The stream ended before completion. The reply may be incomplete.');
    }
  } catch (error) {
    if (epoch === state.turnEpoch && error?.name === 'AbortError') stopRendering(turn);
    if (epoch === state.turnEpoch && error?.name !== 'AbortError') {
      appendTurnError(turn, error.message || String(error));
      toast(error.message || String(error), 'error');
    }
  } finally {
    if (epoch !== state.turnEpoch) return;
    state.activeTurn = null;
    if (state.cancelFallback) {
      clearTimeout(state.cancelFallback);
      state.cancelFallback = 0;
    }
    state.busy = false;
    state.abortController = null;
    await Promise.all([refreshStatus(), refreshSessions(), refreshSwarm()]);
    if (state.tab === 'review') await refreshSessionDiff();
    if (epoch !== state.turnEpoch) return;
    const latestTurn = (state.sessions.turns || []).at(-1);
    if (latestTurn?.node_id && latestTurn.node_id !== previousNode) {
      attachPromptActions(msgEl, latestTurn.node_id);
      attachAnswerActions(turn.el, latestTurn);
    }
    if (state.tab === 'context') refreshOptimize();
    renderTitlebar();
  }
}

async function cancelTurn() {
  if (!state.busy && !state.status?.busy) return;
  const controller = state.abortController;
  try {
    await api.chatCancel();
  } catch {}
  if (!controller || controller !== state.abortController) return;
  toast('Interrupt requested; waiting for the turn to checkpoint…', 'info');
  if (!state.cancelFallback) {
    state.cancelFallback = window.setTimeout(() => {
      state.cancelFallback = 0;
      controller.abort();
    }, 5000);
  }
}

async function approvePlan() {
  try {
    await api.orch({ mode: 'execute' });
    toast('Plan approved — executing', 'ok');
    await refreshStatus();
    await sendMessage('Execute the approved plan.');
  } catch (error) {
    reportError(error);
  }
}

// ----------------------------------------------------------------- composer

const input = $('#input');
const slashMenu = $('#slash-menu');
let composing = false;

function updateComposer() {
  const text = input.value.trim();
  const busy = state.busy || state.status?.busy;
  const hasContent = Boolean(text || state.attachments.length);
  const interrupts = busy && hasContent && (!text.startsWith('/') || text.startsWith('/route '));
  const send = $('#btn-send');
  send.hidden = Boolean(busy && !hasContent);
  send.disabled = !hasContent;
  send.title = interrupts ? 'Interrupt and send (Enter)' : 'Send (Enter)';
  send.setAttribute('aria-label', send.title);
  $('#interrupt-hint').hidden = !interrupts;
  const chips = $('#hero .chips');
  if (chips) chips.hidden = Boolean(input.value);
}

function autosize() {
  updateComposer();
  input.style.height = 'auto';
  input.style.height = `${Math.min(input.scrollHeight, 200)}px`;
}

function hideSlashMenu() {
  slashMenu.hidden = true;
  input.setAttribute('aria-expanded', 'false');
  input.removeAttribute('aria-activedescendant');
}

const cancelOrchDrag = wireOrchSwitch($('#btn-orch'));
let routeChoices = [];
let routeOverride = '';
let defaultRoute = '';

function selectRoute(key) {
  const freeMode = Boolean(state.status?.free_mode || state.status?.mode === 'free');
  const readOnly = !state.busy && !state.status?.orch_enabled && state.status?.mode === 'plan';
  const locked = readOnly || freeMode;
  routeOverride = locked ? '' : key;
  const chosen = routeChoices.find(item => item.key === (routeOverride || defaultRoute));
  const button = $('#btn-workflow');
  $('#workflow-current').textContent = freeMode ? 'Free' : readOnly ? 'Read only' : chosen?.label || 'Workflow';
  button.classList.toggle('overridden', Boolean(locked || routeOverride));
  button.title = freeMode
    ? 'Free mode is active. Model controls the workflow.'
    : readOnly
      ? 'Read-only session. Change access to edit.'
      : chosen?.desc || 'How to work';
  for (const row of $$('#workflow-list button')) {
    row.disabled = locked;
    const current = !locked && row.dataset.key === chosen?.key;
    row.setAttribute('aria-pressed', String(current));
    row.classList.toggle('current', current);
  }
  const busy = state.busy || Boolean(state.status?.busy);
  const orch = $('#btn-orch');
  orch.disabled = !state.status || locked || busy;
  orch.setAttribute('aria-disabled', String(orch.disabled || state.orchPending));
  if (orch.disabled || state.orchPending) cancelOrchDrag();
  for (const row of $$('#mode-seg button')) row.disabled = freeMode || busy || state.orchPending;
  const note = $('#workflow-note');
  note.hidden = !locked;
  note.textContent = freeMode ? 'Free mode controls the workflow. Use /free off in the terminal to change it.'
    : 'Read-only access is active. Choose Edit to enable workflows.';
}

function closeWorkflow() {
  cancelOrchDrag();
  $('#workflow-pop').hidden = true;
  $('#btn-workflow').setAttribute('aria-expanded', 'false');
}

function toggleWorkflow() {
  const panel = $('#workflow-pop');
  if (!panel.hidden) return closeWorkflow();
  closeAgentPicker();
  closeModelPicker();
  hideSlashMenu();
  panel.hidden = false;
  $('#btn-workflow').setAttribute('aria-expanded', 'true');
  ($('#workflow-list [aria-pressed=true]', panel) || $('button:not(:disabled)', panel))?.focus();
}

async function mountRoutes() {
  const { choices, adaptive } = await api.routes();
  routeChoices = choices.map(([key, label, desc]) => ({
    cmd: '/route ' + key, fill: '/route ' + key + ' ', desc, label, key,
  }));
  defaultRoute = adaptive ? 'auto' : '';
  $('#workflow-list').replaceChildren(...routeChoices.map(({key,label,desc}) =>
    h('button', {
      type: 'button', class: 'menu-row', 'data-key': key,
      onclick: () => {
        selectRoute(key === defaultRoute ? '' : key);
        closeWorkflow();
        input.focus();
      },
    }, [
      h('span', {}, [label, h('small', { text: desc })]),
      h('i', { class: 'menu-check', html: ICON.check, 'aria-hidden': 'true' }),
    ])
  ));
  selectRoute('');
}

function appendRoute(turn, route) {
  if (!route || turn.nested) return;
  finalizeStreamingText(turn);
  if (!turn.trail) {
    turn.trail = h('details', { class: 'route-step' }, [
      h('summary', { title: 'Show routing history' }),
    ]);
    if (turn.pending) turn.pending.before(turn.trail);
    else turn.el.append(turn.trail);
  }
  const trail = turn.trail;
  const changed = turn.lastRoute && turn.lastRoute.label !== route.label;
  trail.append(h('div', { class: 'route-entry' }, [
    h('strong', { text: route.phase + ' · ' + route.label }),
    h('span', { text: [route.source, route.model, route.reason].filter(Boolean).join(' · ') }),
  ]));
  const count = trail.childElementCount - 1;
  trail.firstElementChild.replaceChildren(
    h('span', { class: 'route-source', text: route.source }),
    h('strong', { text: route.label }),
    h('span', { class: 'route-phase', text: route.phase }),
    h('span', { class: 'route-why', text: count > 1 ? 'Why? · ' + count + ' steps' : 'Why?' }),
  );
  if (changed) {
    // Also leave a short marker at the precise point where delegation changed.
    turn.el.append(h('details', { class: 'route-change' }, [
      h('summary', { text: turn.lastRoute.label + ' → ' + route.label }),
      h('div', { text: route.reason }),
    ]));
  }
  turn.lastRoute = route;
  pinToBottom();
}

function updateSlashMenu() {
  const value = input.value;
  const routing = /^\/route [^\s]*$/.test(value);
  const open = routing || value.startsWith('/') && !value.includes('\n') && !value.includes(' ');
  if (!open || composing) {
    hideSlashMenu();
    state.slashMatches = [];
    return;
  }
  const query = value.toLowerCase();
  state.slashMatches = (routing ? routeChoices : SLASH_COMMANDS).filter((entry) => entry.cmd.startsWith(query));
  if (!state.slashMatches.length) {
    hideSlashMenu();
    return;
  }
  state.slashIndex = Math.min(state.slashIndex, state.slashMatches.length - 1);
  slashMenu.hidden = false;
  input.setAttribute('aria-expanded', 'true');
  input.setAttribute('aria-activedescendant', `slash-opt-${state.slashIndex}`);
  slashMenu.replaceChildren(
    ...state.slashMatches.map((entry, index) =>
      h('div', {
        class: `slash-item ${index === state.slashIndex ? 'active' : ''}`,
        role: 'option',
        id: `slash-opt-${index}`,
        'aria-selected': String(index === state.slashIndex),
        onmousedown: (event) => {
          event.preventDefault();
          applySlash(entry);
        },
      }, [
        h('span', { class: 'cmd', text: entry.cmd }),
        h('span', { class: 'desc', text: entry.desc }),
      ]),
    ),
  );
}

function applySlash(entry) {
  hideSlashMenu();
  state.slashMatches = [];
  if (entry.fill) {
    input.value = entry.fill;
    input.focus();
    autosize();
    return;
  }
  input.value = '';
  autosize();
  entry.run();
}

function renderAttachStrip() {
  updateComposer();
  const strip = $('#attach-strip');
  if (!strip) return;
  if (!state.attachments.length) {
    strip.hidden = true;
    strip.replaceChildren();
    return;
  }
  strip.hidden = false;
  strip.replaceChildren(
    ...state.attachments.map((att, idx) =>
      h('div', { class: 'attach-chip' }, [
        h('img', { src: att.previewUrl, alt: att.name || 'image' }),
        h('button', {
          type: 'button',
          class: 'attach-remove',
          'aria-label': `Remove ${att.name || 'image'}`,
          text: '×',
          onclick: () => {
            state.attachments.splice(idx, 1);
            renderAttachStrip();
          },
        }),
      ]),
    ),
  );
}

const pendingImages = new WeakMap();

function addImageFiles(fileList) {
  const target = state.attachments;
  const allowed = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];
  for (const file of Array.from(fileList || [])) {
    if (target.length + (pendingImages.get(target) || 0) >= 4) {
      toast('At most 4 images per message', 'info');
      break;
    }
    if (!allowed.includes(file.type)) {
      toast(`Unsupported image type: ${file.type || file.name}`, 'error');
      continue;
    }
    if (file.size > 5 * 1024 * 1024) {
      toast(`Image too large (max 5 MiB): ${file.name}`, 'error');
      continue;
    }
    const reader = new FileReader();
    pendingImages.set(target, (pendingImages.get(target) || 0) + 1);
    reader.onloadend = () => pendingImages.set(target, pendingImages.get(target) - 1);
    reader.onerror = () => toast('Unable to read image', 'error');
    reader.onload = () => {
      const dataUrl = String(reader.result || '');
      const comma = dataUrl.indexOf(',');
      if (comma === -1) return;
      target.push({
        media_type: file.type,
        data: dataUrl.slice(comma + 1),
        name: file.name || 'image',
        previewUrl: dataUrl,
      });
      if (target === state.attachments) renderAttachStrip();
    };
    reader.readAsDataURL(file);
  }
}

async function submit() {
  if (pendingImages.get(state.attachments)) return toast('Still loading images…', 'info');
  const text = input.value.trim();
  const images = state.attachments.slice();
  if (!text && !images.length) return;
  if (/^\/route(?:\s|$)/.test(text) && !routeChoices.some(({cmd}) => text.startsWith(cmd + ' ') && text.slice(cmd.length).trim())) {
    return toast('Choose a strategy and add a goal', 'info');
  }
  const [head, ...rest] = text.split(/\s+/);
  const argument = rest.join(' ').trim();
  const entry = SLASH_COMMANDS.find((command) => command.cmd === head);

  input.value = '';
  state.attachments = [];
  renderAttachStrip();
  autosize();
  hideSlashMenu();

  if (entry?.run) return entry.run();
  if (head === '/fork') {
    const step = argument && /^\d+$/.test(argument) ? Number(argument) : null;
    const nodeId = step ? state.sessions.turns?.[step - 1]?.node_id : (argument || null);
    return forkCloneSession(nodeId);
  }
  if (head === '/revert') {
    if (!argument) return revertToTurn({ steps: 1 });
    if (/^\d+$/.test(argument)) return revertToTurn({ steps: Number(argument) });
    return revertToTurn({ node_id: argument });
  }
  if (head === '/unrevert' || head === '/redo') return unrevertLast();
  if (head === '/model') return modelCommand(argument, activeTarget());
  if (head === '/rename') {
    if (!argument) return toast('Usage: /rename <title>', 'error');
    return renameSession(state.sessions.session_id, argument);
  }
  if (head === '/agent') {
    if (!argument) return toast(`Active agent: ${state.status?.agent || 'build'}`, 'info');
    return setAgent(argument);
  }
  if (head === '/orch') {
    if (!argument || argument === 'status') {
      const s = state.status;
      return toast(
        s?.orch_enabled
          ? `Orch ON (${s.mode}) · P:${s.planner} · E:${s.executor}`
          : 'Orch OFF (single-model mode)',
        'info',
      );
    }
    if (argument === 'on' || argument === 'off') return setOrch(argument === 'on');
    for (const role of ['planner', 'executor']) {
      if (argument === role || argument.startsWith(role + ' ')) {
        return modelCommand(argument.slice(role.length), role);
      }
    }
  }
  const override = routeOverride && text && !text.startsWith('/') ? routeOverride : '';
  if (override || head === '/route') selectRoute('');
  return sendMessage(override ? '/route ' + override + ' ' + text : text, images);
}

// ------------------------------------------------------------------ actions

async function selectWorker(id) {
  state.selectedWorker = id;
  state.workerDiff = '';
  state.workerDiffError = null;
  state.paneKey = '';
  openInspectorTab('swarm');
  await Promise.all([refreshWorkerLog(id, true), refreshWorkerDiff(id)]);
  renderInspector();
}

async function workerAction(id, action, body = {}) {
  try {
    const result = await api.workerAction(id, action, body);
    const detail = result?.result || {};
    if (action === 'verify') {
      toast(
        detail.passed ? `Verified & merged (${detail.diff_stat || 'no diff'})` : 'Verification failed',
        detail.passed ? 'ok' : 'error',
      );
    } else {
      toast(`${action} → ${id}`, 'ok');
    }
  } catch (error) {
    reportError(error);
  }
  await Promise.all([refreshSwarm(), refreshWorkerLog(id, true), refreshWorkerDiff(id)]);
  renderInspector();
}

// Only inactive conversations live here. Keep attachments in this tab, off disk.
const drafts = new Map();

function switchDraft(previous, id) {
  if (input.value || routeOverride || state.attachments.length || pendingImages.get(state.attachments)) {
    drafts.set(previous, {
      text: input.value, start: input.selectionStart, end: input.selectionEnd,
      images: state.attachments, route: routeOverride,
    });
  }
  const saved = drafts.get(id);
  drafts.delete(id);
  input.value = saved?.text || '';
  input.setSelectionRange(saved?.start || 0, saved?.end || 0);
  state.attachments = saved?.images || [];
  selectRoute(saved?.route || '');
  hideSlashMenu();
  renderAttachStrip();
  autosize();
}

function noteSession(id) {
  if (!id || state.hydratedSessionId === id) return false;
  if (state.hydratedSessionId) switchDraft(state.hydratedSessionId, id);
  state.hydratedSessionId = id;
  state.daemonSeq = -1;
  state.remoteTurn = null;
  state.children.clear();
  invalidateReview();
  return true;
}

function invalidateReview() {
  state.sessionDiff = null;
  state.sessionDiffError = null;
  state.sessionDiffEpoch += 1;
}

async function applySessionState(
  data,
  { resetSwarm = false, hydrate = true, refreshInspectorNow = false } = {},
) {
  sessionsRequest += 1;
  state.sessions = data;
  state.lastUsage = data.last_usage ?? null;
  if (!hydrate || !noteSession(data.session_id)) invalidateReview();
  if (resetSwarm) {
    state.selectedWorker = null;
    state.selectedSubagent = null;
    state.subagentDetail = null;
    state.workerLogs = {};
    state.workerDiff = '';
    state.workerDiffError = null;
  }
  renderTranscript(data.transcript);
  renderTitlebar();
  if (resetSwarm) {
    await Promise.all([refreshStatus(), refreshSwarm()]);
  } else {
    await refreshStatus();
  }
  renderSessions();
  if (refreshInspectorNow || state.tab === 'review') renderInspector();
}

function isCurrentSessionEmpty() {
  return (
    Boolean(state.sessions?.configured) &&
    !state.busy &&
    !(state.sessions?.transcript?.length) &&
    !(state.sessions?.turns?.length) &&
    !(state.sessions?.nodes?.length)
  );
}

async function newSession(workspace = undefined) {
  if (modelChanges) await modelWrite;
  const currentWs = state.sessions?.active_workspace ?? state.status?.session_workspace ?? null;
  const targetWs = workspace === undefined ? currentWs : workspace;
  if (isCurrentSessionEmpty() && targetWs === currentWs) {
    input?.focus();
    toast('Already in a fresh session', 'info');
    return;
  }
  try {
    const data = await api.sessionNew(workspace);
    await applySessionState(data, { resetSwarm: true, hydrate: true });
    toast(
      data.active_workspace
        ? `Started session in ${data.active_project_name || workspaceLabel(data.active_workspace)}`
        : 'Started standalone session',
      'ok',
    );
  } catch (error) {
    reportError(error);
  }
}

async function resumeSession(sessionId) {
  if (modelChanges) await modelWrite;
  if (!sessionId || sessionId === state.sessions.session_id) return;
  try {
    const data = await api.sessionResume(sessionId);
    await applySessionState(data, { resetSwarm: true, hydrate: true });
    if (window.matchMedia('(pointer: fine)').matches) input.focus();
  } catch (error) {
    reportError(error);
  }
}

function promptRenameSession(session) {
  const next = window.prompt('Rename session:', session.title || session.id);
  if (next && next.trim()) {
    renameSession(session.id, next.trim());
  }
}

async function renameSession(sessionId, title) {
  try {
    const data = await api.sessionRename(sessionId, title);
    if (data.sessions) state.sessions.sessions = data.sessions;
    if (data.standalone_sessions) state.sessions.standalone_sessions = data.standalone_sessions;
    if (data.projects) state.sessions.projects = data.projects;
    renderSessions();
    await refreshStatus();
    toast(`Renamed → ${title}`, 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function deleteSession(sessionId) {
  try {
    const data = await api.sessionDelete(sessionId);
    if (data.sessions) state.sessions.sessions = data.sessions;
    if (data.standalone_sessions) state.sessions.standalone_sessions = data.standalone_sessions;
    if (data.projects) state.sessions.projects = data.projects;
    if (data.session_id && data.session_id !== state.hydratedSessionId) {
      await refreshSessions();
    }
    drafts.delete(sessionId);
    await refreshStatus();
    renderSessions();
    toast('Session deleted', 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function resumeBranch(nodeId) {
  try {
    const data = await api.fork(nodeId);
    await applySessionState(data, { hydrate: false, refreshInspectorNow: true });
    toast('Branch resumed', 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function continueSubagent(id) {
  const task = window.prompt(`Follow-up for subagent ${id}:`);
  if (!task?.trim()) return;
  const child = state.children.get(id);
  const msg = h('div', { class: 'msg user' }, [h('div', { class: 'bubble', text: task.trim() })]);
  if (child) {
    child.details.open = true;
    child.el.append(msg);
  }
  try {
    await api.subagentContinue(id, task.trim());
    toast(`Follow-up sent to subagent ${id}`, 'ok');
  } catch (error) {
    msg.remove();
    reportError(error);
  }
}

async function retryInFork(nodeId) {
  if (state.busy || state.status?.busy) return toast('Wait for this task to finish', 'info');
  try {
    const data = await api.retryInFork(nodeId);
    await applySessionState(data, { resetSwarm: true, refreshInspectorNow: true });
    if (state.hydratedSessionId !== data.session_id) return;
    stagePrompt(data.prefill_prompt);
    toast('New chat ready. Review the text and reattach any images before sending.', 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function forkCloneSession(nodeId = null) {
  try {
    const data = await api.forkClone(nodeId);
    await applySessionState(data, { resetSwarm: true, hydrate: true, refreshInspectorNow: true });
    toast(`Forked into new session: ${data.title || data.session_id}`, 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function revertToTurn(body = { steps: 1 }) {
  try {
    const data = await api.revertSession(body);
    await applySessionState(data, { hydrate: false, refreshInspectorNow: true });
    if (data.prefill_prompt && !input.value && !state.attachments.length) {
      input.value = data.prefill_prompt;
      autosize();
      input.focus();
    }
    const restored = (data.restored_files || []).length;
    const deleted = (data.deleted_files || []).length;
    toast(`Reverted (${restored} restored, ${deleted} deleted) · Unrevert available in Plan & Context`, 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function unrevertLast() {
  try {
    const data = await api.unrevertSession();
    await applySessionState(data, { hydrate: false, refreshInspectorNow: true });
    toast('Unreverted last rollback', 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function clearSession() {
  try {
    await api.clearSession();
    invalidateReview();
    await refreshSessions(true);
    if (state.tab === 'review') renderInspector();
    renderTitlebar();
    toast('Session cleared', 'ok');
  } catch (error) {
    reportError(error);
  }
}

async function removeKey(provider) {
  try {
    const result = await api.vaultRemove(provider);
    toast(result.message, 'ok');
    await refreshStatus();
  } catch (error) {
    reportError(error);
  }
}

async function compactOldest() {
  const total = Number(state.optimize?.compaction?.visible_messages ?? state.sessions.nodes.length);
  if (total < 2) return toast('Nothing to fold yet', 'info');
  const end = Math.max(Math.floor(total / 2) - 1, 0);
  return foldRange(0, end, `Folded the first ${end + 1} messages from the hub`);
}

async function setPin(index, enabled) {
  try {
    await api.pin(index, enabled);
    await refreshOptimize();
  } catch (error) {
    reportError(error);
  }
}

async function foldRange(start, end, summary) {
  try {
    await api.fold(start, end, summary);
    toast(`Folded messages ${start}..=${end}`, 'ok');
    await refreshOptimize();
    openInspectorTab('context');
  } catch (error) {
    reportError(error);
  }
}

async function unfold(foldId) {
  try {
    await api.unfold(foldId);
    toast(`Unfolded ${foldId}`, 'ok');
    await refreshOptimize();
  } catch (error) {
    reportError(error);
  }
}

function showOptimize() {
  openOptimizeModal();
}

// ------------------------------------------------------------------ refresh

let statusInFlight = false;
let statusRequest = 0;
let swarmInFlight = false;

async function refreshStatus(force = false) {
  if (statusInFlight && !force) return;
  const request = ++statusRequest;
  statusInFlight = true;
  try {
    const wasBusy = state.status?.busy === true;
    const status = await api.status();
    if (request !== statusRequest) return;
    const key = slotKey(state.pickerTarget);
    const changed = ['', '_effort', '_provider', '_levels'].some(suffix =>
      JSON.stringify(state.status?.[key + suffix]) !== JSON.stringify(status[key + suffix]));
    state.status = status;
    if (changed && !modelChanges && !$('#model-pop').hidden && !$('.coui-slider[data-dragging="true"]')) {
      renderModelList();
    }
    if (wasBusy && state.status?.busy !== true && state.tab === 'review' && state.sessionDiffError) {
      refreshSessionDiff();
    }
    renderTitlebar();
    renderVault();
  } catch (error) {
    reportError(error);
  } finally {
    if (request === statusRequest) statusInFlight = false;
  }
}

let sessionsRequest = 0;
async function refreshSessions(replay = false) {
  const request = ++sessionsRequest;
  try {
    const data = await api.sessions();
    if (request !== sessionsRequest || state.busy) return;
    state.sessions = data;
    state.lastUsage = data.last_usage ?? null;
    if (data.configured && data.session_id) {
      const changed = noteSession(data.session_id);
      if (changed || replay) renderTranscript(data.transcript);
      if (changed && state.tab === 'review') renderInspector();
    }
  } catch (error) {
    if (error.status !== 409) reportError(error);
  }
  renderSessions();
  renderTitlebar();
}

async function refreshSwarm() {
  if (swarmInFlight) return;
  swarmInFlight = true;
  try {
    const snapshot = await api.swarmSnapshot(state.swarm.cursor);
    const seen = new Set(state.swarm.events.map((event) => event.seq));
    const events = state.swarm.events.concat(
      (snapshot.events || []).filter((event) => !seen.has(event.seq)),
    );
    state.swarm = { ...state.swarm, ...snapshot, events: events.slice(-400) };
    state.subagents = snapshot.subagents || [];
    if (
      state.selectedSubagent &&
      !state.subagents.some((s) => s.id === state.selectedSubagent)
    ) {
      state.selectedSubagent = null;
      state.subagentDetail = null;
    }
    if (
      state.selectedWorker &&
      !state.swarm.tasks.some((task) => task.id === state.selectedWorker)
    ) {
      state.selectedWorker = null;
      state.workerDiff = '';
    }
    const workers = state.swarm.tasks.filter((task) => task.worker).slice(0, 8);
    await Promise.allSettled(workers.map((task) => refreshWorkerLog(task.id, false)));
  } catch (error) {
    reportError(error);
  } finally {
    swarmInFlight = false;
  }
  renderInspector();
  renderTitlebar();
}

const workerLogInFlight = new Set();
const workerLogEpoch = new Map();
let workerDiffReqId = 0;

async function refreshWorkerLog(id, reset) {
  if (!reset && workerLogInFlight.has(id)) return;
  const epoch = reset
    ? (workerLogEpoch.get(id) || 0) + 1
    : workerLogEpoch.get(id) || 0;
  if (reset) workerLogEpoch.set(id, epoch);
  const since = reset ? 0 : (state.workerLogs[id]?.next || 0);
  workerLogInFlight.add(id);
  try {
    const data = await api.workerLog(id, since);
    if ((workerLogEpoch.get(id) || 0) !== epoch) return;
    const latest = state.workerLogs[id] || { lines: [], next: 0, model: null, paused: false };
    if (!reset && data.next <= latest.next && !(data.lines && data.lines.length)) return;
    const lines = reset ? data.lines : [...latest.lines, ...data.lines];
    state.workerLogs[id] = {
      lines: lines.slice(-2000),
      next: data.next,
      model: data.model || latest.model,
      paused: data.paused,
    };
  } catch (error) {
    if (error.status === 503 || error.status === 502) {
      if (!state.workerLogs[id]) {
        state.workerLogs[id] = { lines: [], next: 0, model: null, paused: false };
      }
    } else if (error.status !== 409) {
      reportError(error);
    }
  } finally {
    workerLogInFlight.delete(id);
  }
}

async function refreshWorkerDiff(id) {
  if (!id) return;
  const reqId = ++workerDiffReqId;
  try {
    const data = await api.workerDiff(id);
    if (reqId !== workerDiffReqId || state.selectedWorker !== id) return;
    state.workerDiff = data.diff || '';
    state.workerDiffError = null;
  } catch (error) {
    if (reqId !== workerDiffReqId || state.selectedWorker !== id) return;
    state.workerDiff = '';
    state.workerDiffError = error.status === 503 ? 'Daemon offline.' : error.message;
  }
}

async function refreshOptimize() {
  try {
    state.optimize = await api.optimize();
  } catch (error) {
    reportError(error);
  }
  renderInspector();
  if (!$('#optimize-modal')?.hidden) renderOptimizeModal();
}

async function refreshAll() {
  await Promise.all([refreshStatus(), refreshSessions(), refreshSwarm(), refreshOptimize()]);
}

// ------------------------------------------------------------------- wiring

function wire() {
  const dismissSessionMenuOutside = (event) => {
    if (sessionMenuAnchor && !sessionMenuAnchor.contains(event.target) && !$('#session-menu').contains(event.target)) {
      closeSessionMenu();
    }
  };
  document.addEventListener('pointerdown', dismissSessionMenuOutside);
  document.addEventListener('focusin', dismissSessionMenuOutside);
  window.addEventListener('resize', () => closeSessionMenu());
  $('.rail').addEventListener('scroll', () => closeSessionMenu());
  // Icons come from the COUI-Kit set, so every glyph has the same optical
  // weight as the controls it sits in — no mixed line-icon vocabularies.
  $('#btn-rail').innerHTML = ICON.rail;
  $('#btn-inspector').innerHTML = ICON.inspector;
  $('#btn-vault-open').innerHTML = ICON.vault;
  const attachBtn = $('#btn-attach');
  const imageFile = $('#image-file');
  if (attachBtn && imageFile) {
    attachBtn.addEventListener('click', () => imageFile.click());
    imageFile.addEventListener('change', () => {
      addImageFiles(imageFile.files);
      imageFile.value = '';
    });
  }
  input?.addEventListener('paste', (event) => {
    const files = Array.from(event.clipboardData?.files || []).filter((f) => f.type.startsWith('image/'));
    if (files.length) {
      event.preventDefault();
      addImageFiles(files);
    }
  });
  const composerForm = $('#composer');
  if (composerForm) {
    composerForm.addEventListener('dragover', (event) => {
      if (event.dataTransfer?.types?.includes('Files')) {
        event.preventDefault();
        composerForm.classList.add('drag-over');
      }
    });
    composerForm.addEventListener('dragleave', () => composerForm.classList.remove('drag-over'));
    composerForm.addEventListener('drop', (event) => {
      composerForm.classList.remove('drag-over');
      const files = Array.from(event.dataTransfer?.files || []).filter((f) => f.type.startsWith('image/'));
      if (files.length) {
        event.preventDefault();
        addImageFiles(files);
      }
    });
  }
  const snavIcons = { keys: ICON.vault, appearance: ICON.theme, workspace: ICON.folder };
  for (const button of $$('.settings-nav button')) {
    const slot = $('.snav-i', button);
    if (slot && snavIcons[button.dataset.settingsTab]) slot.innerHTML = snavIcons[button.dataset.settingsTab];
    button.addEventListener('click', () => openSettingsTab(button.dataset.settingsTab));
    button.addEventListener('keydown', (event) => {
      const tabs = $$('.settings-nav button');
      const from = tabs.indexOf(button);
      let to = null;
      if (event.key === 'ArrowDown' || event.key === 'ArrowRight') to = (from + 1) % tabs.length;
      else if (event.key === 'ArrowUp' || event.key === 'ArrowLeft') to = (from - 1 + tabs.length) % tabs.length;
      else if (event.key === 'Home') to = 0;
      else if (event.key === 'End') to = tabs.length - 1;
      if (to === null || to === from) {
        if (to !== null) event.preventDefault();
        return;
      }
      event.preventDefault();
      tabs[to].focus();
      openSettingsTab(tabs[to].dataset.settingsTab);
    });
  }
  for (const pick of $$('[data-theme-pick]')) {
    pick.addEventListener('click', () => setTheme(pick.dataset.themePick));
  }
  const composerWrap = $('.composer-wrap');
  if (composerWrap) {
    const syncComposerHeight = () => {
      document.documentElement.style.setProperty(
        '--composer-h',
        `${Math.ceil(composerWrap.getBoundingClientRect().height)}px`,
      );
    };
    syncComposerHeight();
    if (typeof ResizeObserver !== 'undefined') {
      new ResizeObserver(() => {
        syncComposerHeight();
        pinToBottom();
      }).observe(composerWrap);
    }
  }
  $('#btn-inspector-close').innerHTML = ICON.close;
  $('#btn-vault-close').innerHTML = ICON.close;
  $('#btn-optimize-close').innerHTML = ICON.close;
  $('#btn-project-close').innerHTML = ICON.close;
  $('#btn-session-new').innerHTML = `${ICON.plus}<span>New chat</span>`;
  $('#btn-project-add').innerHTML = ICON.folder;
  $('#btn-send').innerHTML = ICON.send;
  $('#btn-stop').innerHTML = ICON.stop;
  $('#model-search-icon').innerHTML = ICON.search;
  $('#model-search-icon').className = 'menu-search-icon';
  const tabIcons = { swarm: ICON.users, agents: ICON.ai, board: ICON.grid, context: ICON.book, review: ICON.edit };
  for (const button of $$('.tabs button')) {
    const slot = $('.ti', button);
    if (slot && tabIcons[button.dataset.tab]) slot.innerHTML = tabIcons[button.dataset.tab];
  }

  $('#btn-rail').addEventListener('click', toggleRail);
  $('#btn-theme').addEventListener('click', toggleTheme);
  $('#btn-vault-open').addEventListener('click', () => openVaultModal(false));
  $('#btn-vault-close').addEventListener('click', closeVaultModal);
  $('#vault-modal').addEventListener('click', (event) => {
    if (event.target === $('#vault-modal')) closeVaultModal();
  });
  $('#btn-optimize-close').addEventListener('click', closeOptimizeModal);
  $('#optimize-modal').addEventListener('click', (event) => {
    if (event.target === $('#optimize-modal')) closeOptimizeModal();
  });
  $('#btn-project-add')?.addEventListener('click', openProjectModal);
  $('#btn-project-close')?.addEventListener('click', closeProjectModal);
  $('#btn-project-cancel')?.addEventListener('click', closeProjectModal);
  $('#project-modal')?.addEventListener('click', (event) => {
    if (event.target === $('#project-modal')) closeProjectModal();
  });
  $('#btn-project-up')?.addEventListener('click', () => {
    if (state.projectBrowser.parent) {
      void browseDirs(state.projectBrowser.parent, { syncInput: true, filter: '' });
      $('#project-path-input')?.focus();
    }
  });
  $('#project-path-input')?.addEventListener('input', handleProjectPathInput);
  $('#project-path-input')?.addEventListener('keydown', (event) => {
    const matches = filteredProjectDirs();
    if (event.key === 'ArrowDown') {
      if (!matches.length) return;
      event.preventDefault();
      state.projectBrowser.selectedIdx = (state.projectBrowser.selectedIdx + 1) % matches.length;
      state.projectBrowser.arrowPicked = true;
      renderProjectDirList();
    } else if (event.key === 'ArrowUp') {
      if (!matches.length) return;
      event.preventDefault();
      state.projectBrowser.selectedIdx =
        (state.projectBrowser.selectedIdx - 1 + matches.length) % matches.length;
      state.projectBrowser.arrowPicked = true;
      renderProjectDirList();
    } else if (event.key === 'Tab') {
      const chosen = matches[state.projectBrowser.selectedIdx];
      if (!chosen) return;
      event.preventDefault();
      void browseDirs(chosen.path, { syncInput: true, trailingSlash: true, filter: '' });
    } else if (event.key === 'Enter' && state.projectBrowser.arrowPicked) {
      const chosen = matches[state.projectBrowser.selectedIdx];
      if (!chosen) return;
      event.preventDefault();
      void browseDirs(chosen.path, { syncInput: true, trailingSlash: false, filter: '' });
    }
  });
  $('#project-form')?.addEventListener('submit', (event) => {
    event.preventDefault();
    void submitAddProject();
  });
  $('#btn-inspector').addEventListener('click', () => toggleInspector());
  $('#btn-inspector-close').addEventListener('click', () => toggleInspector(false));
  scrim.addEventListener('click', () => {
    app.classList.remove('rail-open', 'inspector-open');
    scrim.hidden = true;
    syncInspectorButton();
  });

  void mountRoutes().catch(reportError);
  $('#btn-workflow').addEventListener('click', toggleWorkflow);
  $('#workflow-pop').addEventListener('keydown', event => {
    if (!['ArrowDown','ArrowUp'].includes(event.key)) return;
    event.preventDefault();
    const rows = $$('#workflow-pop button:not(:disabled)').filter(row => row.getClientRects().length);
    if (!rows.length) return;
    const index = rows.indexOf(document.activeElement);
    rows[(index + (event.key === 'ArrowDown' ? 1 : -1) + rows.length) % rows.length].focus();
  });
  $('#btn-agent').addEventListener('click', openAgentPicker);
  $('#btn-vault-provider')?.addEventListener('click', openVaultProviderPicker);
  $('#btn-vault-provider')?.addEventListener('keydown', (event) => {
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      if ($('#vault-provider-pop')?.hidden) openVaultProviderPicker();
      $('#vault-provider-list .current, #vault-provider-list .menu-row')?.focus();
    }
  });
  $('#vault-provider-list')?.addEventListener('keydown', (event) => {
    const rows = $$('.menu-row', $('#vault-provider-list'));
    if (!rows.length) return;
    const idx = rows.indexOf(document.activeElement);
    if (event.key === 'ArrowDown') {
      event.preventDefault();
      rows[(idx + 1) % rows.length]?.focus();
    } else if (event.key === 'ArrowUp') {
      event.preventDefault();
      rows[(idx - 1 + rows.length) % rows.length]?.focus();
    } else if (event.key === 'Home') {
      event.preventDefault();
      rows[0]?.focus();
    } else if (event.key === 'End') {
      event.preventDefault();
      rows[rows.length - 1]?.focus();
    }
  });
  const ctxEl = $('#ctx');
  const ctxRing = $('#ctx-ring');
  ctxRing?.addEventListener('click', () => {
    if (!ctxEl) return;
    ctxEl.classList.remove('dismissed');
    const open = ctxEl.classList.toggle('open');
    ctxRing.setAttribute('aria-expanded', String(open));
  });
  ctxEl?.addEventListener('mouseleave', () => {
    ctxEl.classList.remove('dismissed');
  });
  $('#btn-stop').addEventListener('click', cancelTurn);

  for (const button of $$('#mode-seg button')) {
    button.addEventListener('click', () => setMode(button.dataset.mode));
  }
  $('#btn-model').addEventListener('click', () => openModelPicker(false));
  $('#btn-model-planner').addEventListener('click', () => openModelPicker(false, 'planner'));
  $('#btn-model-executor').addEventListener('click', () => openModelPicker(false, 'executor'));
  for (const button of $$('#picker-target-seg button')) {
    button.addEventListener('click', () => {
      state.pickerTarget = button.dataset.target;
      syncPickerMeta();
      renderModelList();
    });
  }
  $('#model-filter').addEventListener('input', (event) => {
    state.modelFilter = event.target.value;
    renderModelList();
  });
  document.addEventListener('click', (event) => {
    if (!$('#workflow-pop').contains(event.target) && !$('#btn-workflow').contains(event.target)) closeWorkflow();
    if (!$('#model-picker').contains(event.target)) closeModelPicker();
    if (!$('#agent-picker').contains(event.target)) closeAgentPicker();
    if ($('#vault-provider-picker') && !$('#vault-provider-picker').contains(event.target)) {
      closeVaultProviderPicker();
    }
    if (ctxEl && !ctxEl.contains(event.target) && ctxEl.classList.contains('open')) {
      ctxEl.classList.remove('open');
      ctxRing?.setAttribute('aria-expanded', 'false');
    }
  });

  for (const button of $$('.tabs button')) {
    button.addEventListener('click', () => {
      if (button.dataset.tab === 'context') refreshOptimize();
      openInspectorTab(button.dataset.tab);
    });
    // WAI-ARIA tabs: arrows wrap, Home/End jump to the ends; focus moves with
    // selection so the next Tab lands past the strip, not inside it.
    button.addEventListener('keydown', (event) => {
      const tabs = $$('.tabs button');
      const from = tabs.indexOf(button);
      let to = null;
      if (event.key === 'ArrowRight') to = (from + 1) % tabs.length;
      else if (event.key === 'ArrowLeft') to = (from - 1 + tabs.length) % tabs.length;
      else if (event.key === 'Home') to = 0;
      else if (event.key === 'End') to = tabs.length - 1;
      if (to === null || to === from) {
        if (to !== null) event.preventDefault();
        return;
      }
      event.preventDefault();
      const next = tabs[to];
      next.focus();
      if (next.dataset.tab === 'context') refreshOptimize();
      openInspectorTab(next.dataset.tab);
    });
  }

  $('#btn-session-new').addEventListener('click', () => newSession(null));

  $('#vault-form').addEventListener('submit', (event) => {
    event.preventDefault();
    const provider = $('#vault-provider').value;
    const key = $('#vault-key').value.trim();
    if (!key) return toast('Paste an API key first', 'error');
    $('#btn-vault-save').disabled = true;
    api
      .auth(provider, key)
      .then(async (result) => {
        $('#vault-key').value = '';
        toast(result.message, 'ok');
        await Promise.all([refreshStatus(), loadModels(), refreshSessions()]);
      })
      .catch(reportError)
      .finally(() => {
        $('#btn-vault-save').disabled = false;
      });
  });

  $('#qa-refresh').addEventListener('click', refreshAll);
  $('#qa-optimize').addEventListener('click', () => {
    closeVaultModal();
    showOptimize();
  });
  $('#qa-models').addEventListener('click', () => {
    closeVaultModal();
    openModelPicker(true);
  });
  $('#composer').addEventListener('submit', (event) => {
    event.preventDefault();
    submit();
  });
  input.addEventListener('input', () => {
    autosize();
    updateSlashMenu();
  });
  input.addEventListener('compositionstart', () => {
    composing = true;
  });
  input.addEventListener('compositionend', () => {
    composing = false;
    updateSlashMenu();
  });
  input.addEventListener('keydown', (event) => {
    if (event.isComposing) return;
    if (!slashMenu.hidden && state.slashMatches.length) {
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        state.slashIndex = (state.slashIndex + 1) % state.slashMatches.length;
        updateSlashMenu();
        return;
      }
      if (event.key === 'ArrowUp') {
        event.preventDefault();
        state.slashIndex = (state.slashIndex - 1 + state.slashMatches.length) % state.slashMatches.length;
        updateSlashMenu();
        return;
      }
      if (event.key === 'Tab' || (event.key === 'Enter' && !event.shiftKey)) {
        event.preventDefault();
        applySlash(state.slashMatches[state.slashIndex]);
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        // Stop here: the document-level handler would otherwise see an already
        // dismissed layer, find nothing to close, and abort the running turn.
        event.stopPropagation();
        hideSlashMenu();
        return;
      }
    }
    if (event.key === 'Enter' && !event.shiftKey) {
      event.preventDefault();
      submit();
    }
  });

  document.addEventListener('keydown', (event) => {
    const meta = event.metaKey || event.ctrlKey;
    if (meta && event.key.toLowerCase() === 'k') {
      event.preventDefault();
      input.focus();
    } else if (meta && event.key.toLowerCase() === 'b') {
      event.preventDefault();
      toggleRail();
    } else if (meta && event.key.toLowerCase() === 'i') {
      event.preventDefault();
      toggleInspector();
    } else if (event.key === 'Escape') {
      if (!dismissTopLayer() && state.busy) cancelTurn();
    }
  });

  narrowRail.addEventListener('change', syncLayout);
  narrowInspector.addEventListener('change', syncLayout);
}

// --------------------------------------------------------------------- boot

async function boot() {
  initTheme();
  wire();
  syncLayout();
  showHero();
  renderTitlebar();
  renderSessions();
  renderVault();
  renderInspector();
  await refreshStatus();
  state.lastEventSeq = (state.status?.event_cursor || 1) - 1;
  await refreshSessions();
  connectGlobalEvents();
  await Promise.all([refreshSwarm(), loadModels(), refreshOptimize()]);
  setInterval(refreshStatus, 4000);
  setInterval(() => {
    if (!state.busy) refreshSessions();
  }, 4000);
  setInterval(() => {
    refreshSwarm();
    if (state.selectedWorker && state.tab === 'swarm') {
      refreshWorkerDiff(state.selectedWorker).then(renderInspector);
    }
  }, 2500);
  setInterval(() => {
    if (state.tab === 'context' || !$('#optimize-modal')?.hidden) refreshOptimize();
  }, 12000);
}

boot();
