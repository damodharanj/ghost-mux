import { createContext } from 'react';

// Shared by the workspace's panels: server access, the active folder, and layout helpers.
export const WorkspaceContext = createContext(null);
