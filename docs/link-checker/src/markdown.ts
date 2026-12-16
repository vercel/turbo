import fs from "node:fs/promises";
import { unified } from "unified";
import remarkParse from "remark-parse";
import remarkRehype from "remark-rehype";
import rehypeParse from "rehype-parse";
import rehypeRaw from "rehype-raw";
import { visit } from "unist-util-visit";
import { selectAll } from "hast-util-select";
import GitHubSlugger from "github-slugger";
import matter from "gray-matter";

export interface Document {
  /** the Markdown file itself, without from-matter */
  content: string;

  /** the path to this markdown file */
  path: string;

  /** the headings found in this markdown file */
  headings: string[];

  frontMatter: {
    title: string;
    description: string;
  };
}

export type ErrorType = "link" | "hash" | "source" | "related";

export type LinkError = {
  type: ErrorType;
  href: string;
  doc: Document;
};

/** where to look for docs (.mdx files) */
const DOCS_PATH = ".";
const EXCLUDED_HASHES: string[] = [
  // Start: hashlinks created by Fumadocs
  "create-turbo-config",
  "add-package-manager",
  "set-default-outputs"
  // End: hashlinks created by Fumadocs
];

/** These paths exist, just not in our Markdown files */
const EXCLUDED_PATHS = ["/api/remote-cache-spec", "/discord", "/docs/openapi"];

const slugger = new GitHubSlugger();

/** Collect the paths of all .mdx files we care about */
const getAllMdxFilePaths = async (): Promise<string[]> => {
  const allFiles = await fs.readdir(DOCS_PATH, { recursive: true });
  return allFiles.filter(
    (file) => file.endsWith(".mdx") && !file.startsWith("openapi/")
  );
};

type JsxTag = {
  kind: "open" | "close" | "self-closing";
  start: number;
  end: number;
};

const NO_CLOSING_BRACKET = "no-closing-bracket";

const isUpper = (char: string | undefined): boolean =>
  typeof char === "string" && char >= "A" && char <= "Z";

const isWordChar = (char: string | undefined): boolean =>
  typeof char === "string" &&
  ((char >= "a" && char <= "z") ||
    (char >= "A" && char <= "Z") ||
    (char >= "0" && char <= "9") ||
    char === "_");

const isWhitespace = (char: string | undefined): boolean =>
  typeof char === "string" && /\s/.test(char);

// Reads one JSX tag starting at `start`, looking no further than its closing
// `>`. Unmatched tags are left in place instead of rescanning the rest of the
// heading, so many unmatched tags cost linear time. Returns
// `NO_CLOSING_BRACKET` when no `>` follows, which means no later tag can form.
const parseJsxTag = (
  text: string,
  start: number
): JsxTag | typeof NO_CLOSING_BRACKET | undefined => {
  if (text[start + 1] === "/") {
    if (!isUpper(text[start + 2])) {
      return undefined;
    }
    let cursor = start + 3;
    while (isWordChar(text[cursor])) {
      cursor++;
    }
    return text[cursor] === ">"
      ? { kind: "close", start, end: cursor + 1 }
      : undefined;
  }

  if (!isUpper(text[start + 1])) {
    return undefined;
  }

  let cursor = start + 2;
  while (isWordChar(text[cursor])) {
    cursor++;
  }

  if (text[cursor] === ">") {
    return { kind: "open", start, end: cursor + 1 };
  }
  if (text[cursor] === "/" && text[cursor + 1] === ">") {
    return { kind: "self-closing", start, end: cursor + 2 };
  }
  if (!isWhitespace(text[cursor])) {
    return undefined;
  }

  let end = cursor + 1;
  while (end < text.length && text[end] !== ">") {
    end++;
  }
  if (end === text.length) {
    return NO_CLOSING_BRACKET;
  }

  return {
    kind: text[end - 1] === "/" ? "self-closing" : "open",
    start,
    end: end + 1
  };
};

const tokenizeJsxTags = (text: string): JsxTag[] => {
  const tags: JsxTag[] = [];
  let searchFrom = 0;

  while (searchFrom < text.length) {
    const start = text.indexOf("<", searchFrom);
    if (start === -1) {
      break;
    }

    const tag = parseJsxTag(text, start);
    if (tag === NO_CLOSING_BRACKET) {
      break;
    }
    if (tag === undefined) {
      searchFrom = start + 1;
      continue;
    }

    tags.push(tag);
    searchFrom = tag.end;
  }

  return tags;
};

// Strips JSX components from heading text so slugs match the rendered output.
// The link checker parses raw markdown (not MDX), so JSX tags like
// <ExperimentalBadge>Experimental</ExperimentalBadge> appear as text.
const stripJsxComponents = (text: string): string => {
  const tags = tokenizeJsxTags(text);

  const nextClosingTag: Array<number | undefined> = [];
  let closestClosingTag: number | undefined;
  for (let index = tags.length - 1; index >= 0; index--) {
    nextClosingTag[index] = closestClosingTag;
    if (tags[index].kind === "close") {
      closestClosingTag = index;
    }
  }

  let stripped = "";
  let cursor = 0;
  let index = 0;
  while (index < tags.length) {
    const tag = tags[index];

    if (tag.start < cursor) {
      index++;
      continue;
    }

    if (tag.kind === "self-closing") {
      stripped += text.slice(cursor, tag.start);
      cursor = tag.end;
      index++;
      continue;
    }

    if (tag.kind === "close") {
      index++;
      continue;
    }

    const closingTagIndex = nextClosingTag[index];
    if (closingTagIndex === undefined) {
      index++;
      continue;
    }

    stripped += text.slice(cursor, tag.start);
    cursor = tags[closingTagIndex].end;
    index = closingTagIndex + 1;
  }
  stripped += text.slice(cursor);

  return stripped.trim();
};

// Returns the slugs of all headings in a tree
const getHeadingsFromMarkdownTree = (
  tree: ReturnType<typeof markdownProcessor.parse>
): string[] => {
  const headings: string[] = [];
  slugger.reset();

  visit(tree, "heading", (node) => {
    let headingText = "";
    visit(node, (innerNode: any) => {
      if (innerNode.value) {
        headingText += innerNode.value;
      }
    });
    headingText = stripJsxComponents(headingText);
    const slugified = slugger.slug(headingText);
    headings.push(slugified);
  });

  return headings;
};

/** Create a processor to parse MDX content */
const markdownProcessor = unified()
  .use(remarkParse)
  .use(remarkRehype)
  .use(rehypeRaw)
  .use(function compiler() {
    // A compiler is required, and we only need the AST, so we can
    // just return it.
    // @ts-ignore
    this.Compiler = function treeCompiler(tree) {
      return tree;
    };
  });

const filePathToUrl = (filePath: string): string =>
  // "/" prefix makes it easier to compare internal links
  "/" + filePath.replace(".mdx", "");

const validateFrontmatter = (path: string, data: Record<string, unknown>) => {
  if (!data.title) {
    throw new Error(`Document is missing a title: ${path}`);
  }
  if (!data.description) {
    throw new Error(`Document is missing a description: ${path}`);
  }
  return data as {
    title: string;
    description: string;
  };
};

const getIdsFromHhtmlNodes = (tree: any) => {
  const htmlNodes = tree.children
    .filter((node: any) => node.type === "html")
    .map((node: any) => unified().use(rehypeParse).parse(node.value));

  return selectAll("[id]", htmlNodes[0]).map(
    (node) => node.properties.id as string
  );
};

/**
 * Create a map of documents with their paths as keys and
 * document content and metadata as values
 * The key varies between doc pages and error pages
 * error pages: `/docs/messages/example`
 * doc pages: `api/example`
 */
const prepareDocumentMapEntry = async (
  path: string
): Promise<[string, Document]> => {
  try {
    const mdxContent = await fs.readFile(path, "utf8");
    const { content, data } = matter(mdxContent);
    const frontMatter = validateFrontmatter(path, data);

    const tree = markdownProcessor.parse(content);

    const ids = getIdsFromHhtmlNodes(tree);
    const headings = [...getHeadingsFromMarkdownTree(tree), ...ids];

    const normalizedUrlPath = filePathToUrl(path);

    return [normalizedUrlPath, { content, path, headings, frontMatter }];
  } catch (error) {
    throw new Error(`Error preparing document map for file ${path}: ${error}`);
  }
};

const hashExistsInHeadings = (headings: string[], hash: string): boolean =>
  headings.includes(hash);

/** Checks if the links point to existing documents */
const validateInternalLink =
  (documentMap: Map<string, Document>) => (doc: Document, href: string) => {
    // /docs/api/example#heading -> ["/docs/api/example", "heading""]
    const [link, hash] = href.replace(DOCS_PATH, "").split("#", 2);

    if (EXCLUDED_PATHS.includes(link)) {
      return [];
    }

    let foundPage = documentMap.get(link);

    if (!foundPage) {
      foundPage = documentMap.get(`${link}/index`);
    }

    const errors: LinkError[] = [];

    if (!foundPage) {
      errors.push({
        type: "link",
        href,
        doc
      });
    } else if (hash && !EXCLUDED_HASHES.includes(hash)) {
      // Check if the hash link points to an existing section within the document
      const hashFound = hashExistsInHeadings(foundPage.headings, hash);

      if (!hashFound) {
        errors.push({
          type: "hash",
          href,
          doc
        });
      }
    }

    return errors;
  };

/** Checks if the hash links point to existing sections within the same document */
const validateHashLink = (doc: Document, href: string) => {
  const hashLink = href.replace("#", "");
  if (EXCLUDED_HASHES.includes(hashLink)) {
    return [];
  }

  if (doc.headings.includes(hashLink)) {
    return [];
  }

  const linkError: LinkError = {
    type: "hash",
    href,
    doc
  };
  return [linkError];
};

/** Traverse the document tree and validate links */
const traverseTreeAndValidateLinks = (
  documentMap: Map<string, Document>,
  tree: unknown,
  doc: Document
): LinkError[] => {
  const errors: LinkError[] = [];

  try {
    visit(tree, (node: any) => {
      if (node.type === "element" && node.tagName === "a") {
        const href = node.properties.href;

        if (!href) {
          return;
        }

        if (href.startsWith("/")) {
          errors.push(...validateInternalLink(documentMap)(doc, href));
        } else if (href.startsWith("#")) {
          errors.push(...validateHashLink(doc, href));
        }
      }
    });
  } catch (error) {
    throw new Error(`Error traversing tree: ${error}`);
  }

  return errors;
};

/**
 * this function will look through all Mdx files and compile a list of `LinkError`s
 */
export const collectLinkErrors = async (): Promise<LinkError[]> => {
  const allMdxFilePaths = await getAllMdxFilePaths();
  if (allMdxFilePaths.length === 0) {
    throw new Error("No files were found for processing.");
  }

  const documentMap = new Map(
    await Promise.all(allMdxFilePaths.map(prepareDocumentMapEntry))
  );

  const reportsWithErrors = allMdxFilePaths.map(async (filePath) => {
    const doc = documentMap.get(filePathToUrl(filePath));
    if (!doc) {
      return null;
    }
    const vFile = await markdownProcessor.process(doc.content);
    const tree = vFile.result;
    const linkErrors = traverseTreeAndValidateLinks(documentMap, tree, doc);
    if (linkErrors.length > 0) {
      return linkErrors;
    }
    return null;
  });

  const results = await Promise.all(reportsWithErrors);
  const linkErrors = results.filter((report) => report !== null).flat();
  return linkErrors;
};
