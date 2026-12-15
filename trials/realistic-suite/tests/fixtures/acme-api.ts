import { expect, type APIRequestContext } from '@playwright/test';

export type ProjectInput = {
  name: string;
  owner?: string;
  status?: 'planned' | 'active' | 'on-hold' | 'done';
  priority?: 'low' | 'medium' | 'high';
  due?: string;
  tags?: string[];
  description?: string;
  tasks?: { title: string; done?: boolean }[];
};

export type Project = Required<Omit<ProjectInput, 'tasks'>> & {
  id: number;
  tasks: { id: number; title: string; done: boolean }[];
};

/** Thin typed client over the Acme Tasks REST API, used to arrange and inspect state. */
export class AcmeApi {
  constructor(private readonly request: APIRequestContext) {}

  async reset() {
    const res = await this.request.post('/api/reset');
    expect(res.status(), 'test data reset should succeed').toBe(204);
  }

  async createProject(input: ProjectInput): Promise<Project> {
    const res = await this.request.post('/api/projects', { data: input });
    expect(res, `create project "${input.name}"`).toBeOK();
    return res.json();
  }

  async getProject(id: number): Promise<Project> {
    const res = await this.request.get(`/api/projects/${id}`);
    expect(res).toBeOK();
    return res.json();
  }

  async listProjects(): Promise<Array<{ id: number; name: string; status: string }>> {
    const res = await this.request.get('/api/projects');
    expect(res).toBeOK();
    return res.json();
  }

  async uploadFiles(files: { name: string; mimeType: string; content: string }[]) {
    const form = new FormData();
    for (const f of files) form.append('files', new Blob([f.content], { type: f.mimeType }), f.name);
    const res = await this.request.post('/api/files', { multipart: form });
    expect(res.status()).toBe(201);
    return res.json();
  }
}
