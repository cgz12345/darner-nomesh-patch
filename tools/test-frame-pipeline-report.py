import importlib.util
import unittest
from pathlib import Path

import numpy as np

spec=importlib.util.spec_from_file_location("frame_report",Path(__file__).with_name("frame-pipeline-report.py"))
m=importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


def aggregate(pos, rgb):
    groups=pos.reshape(18,2,32,2,3).transpose(0,2,1,3,4).reshape(-1,4,3)
    colors=rgb.reshape(18,2,32,2,3).transpose(0,2,1,3,4).reshape(-1,4,3)
    weights=groups[:,:,2]**2
    weight=weights.sum(axis=1)
    centroid=(groups*weights[...,None]).sum(axis=1)/weight[:,None]
    color=(colors*weights[...,None]).sum(axis=1)/weight[:,None]
    coherent=(np.linalg.norm(groups-centroid[:,None,:],axis=2).max(axis=1)<=.025*centroid[:,2]) & (
        np.abs(colors-color[:,None,:]).max(axis=1)<=np.maximum(.0015,.05*color)).all(axis=1)
    pp=np.concatenate([centroid[coherent],groups[~coherent].reshape(-1,3)])
    rr=np.concatenate([color[coherent],colors[~coherent].reshape(-1,3)])
    ww=np.concatenate([weight[coherent],weights[~coherent].reshape(-1)])
    return pp,rr,ww,coherent


def gather(probe,pos,rgb,weights):
    d=pos[None,:,:]-probe[:,None,:]
    dd=(d*d).sum(axis=2)
    r2=.25+.0025*probe[:,2]**2
    w=weights[None,:]/(dd+r2[:,None])
    direction=d/np.sqrt(dd+.25*r2[:,None])[...,None]
    w/=w.sum(axis=1,keepdims=True)
    mean=w@rgb
    toward=np.einsum("ij,ijk->ik",w,direction)
    sh=np.einsum("ij,jc,ijk->ick",w,rgb,direction)-mean[:,:,None]*toward[:,None,:]
    return mean,sh


class FramePipeline(unittest.TestCase):
    def test_reproduction_geometry_and_metric(self):
        metrics=m.summarize(m.cpu_reference(),False)
        self.assertEqual(metrics["visible_frames"],23)
        self.assertEqual(metrics["offscreen_frames"],9)
        self.assertEqual(metrics["visible_retention"],1)
        self.assertEqual(metrics["offscreen_retention"],0)
        self.assertGreater(metrics["offscreen_red_rmse"],.4)

    def test_no_metrics_for_incomplete_sequence(self):
        with self.assertRaises(ValueError):
            m.summarize(m.cpu_reference()[:-1],False)

    def test_coherent_cell_aggregate_preserves_flat_uniform_energy(self):
        x,y=np.meshgrid((np.arange(64)+.5)/64*2-1,(np.arange(36)+.5)/36*2-1)
        for z in (1.,5.,20.,100.):
            p=np.stack([x*.45*64/36*z,-y*.45*z,np.full_like(x,z)],axis=-1)
            rgb=np.full_like(p,.045)
            rgb[10:14,20:24]=[2.,.05,.02]
            p[18:,32:,2]*=1.7
            pp,rr,ww,mask=aggregate(p,rgb)
            self.assertGreater(mask.sum(),200)
            self.assertLess(len(pp),1800)
            probe=p.reshape(-1,3)[::31]
            a,sha=gather(probe,p.reshape(-1,3),rgb.reshape(-1,3),p[:,:,2].reshape(-1)**2)
            b,shb=gather(probe,pp,rr,ww)
            self.assertLess(np.max(np.abs(a-b)),.005)
            self.assertLess(np.max(np.abs(sha-shb)),.005)

    def test_clipped_and_chromatic_edges_never_merge(self):
        x,y=np.meshgrid((np.arange(64)+.5)/64*2-1,(np.arange(36)+.5)/36*2-1)
        p=np.stack([x*.8,-y*.45,np.ones_like(x)],axis=-1)
        rgb=np.full_like(p,.04)
        rgb[0,0]=[3.,0.,0.]
        p[0,2,2]=2.
        _,_,_,mask=aggregate(p,rgb)
        self.assertFalse(mask[0])
        self.assertFalse(mask[1])


if __name__=="__main__":
    unittest.main()
