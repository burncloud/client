#!/usr/bin/env python3
"""Synthetic checks for GPU evidence parser and no-false-positive acceptance."""
import runpy
from pathlib import Path
import unittest
from unittest.mock import patch

m=runpy.run_path(str(Path(__file__).with_name('test-gpu-acceptance.py')))


class GPUAcceptanceEvidence(unittest.TestCase):
    def test_cpu_host_buffer_not_gpu(self):
        log='load_tensors: offloaded 0/25 layers to GPU\nload_tensors: CUDA_Host model buffer size = 245.00 MiB\nload_tensors: CPU_Mapped model buffer size = 27.30 MiB'
        self.assertEqual(m['device_buffer_and_layers'](log),{'layers_offloaded':0,'layers_reported_total':25,'cuda_device_model_buffer_mib':0})
        control={'real_inference':True,'driver_mapped':True,'placement':m['device_buffer_and_layers'](log),'resident_process_gpu_memory_mib':64,'sm_utilization_samples':[]}
        m['check_arm']('control',control,False)  # a driver context need not use 0 MiB
        with self.assertRaises(ValueError):m['check_arm']('false GPU claim',control,True)

    def test_offload_summary_alone_insufficient(self):
        log='load_tensors: offloaded 25/25 layers to GPU\nload_tensors: CUDA_Host model buffer size = 245.00 MiB'
        ret={'real_inference':True,'driver_mapped':True,'placement':m['device_buffer_and_layers'](log),'resident_process_gpu_memory_mib':64,'sm_utilization_samples':[10]}
        with self.assertRaises(ValueError):m['check_arm']('gpu',ret,True)

    def test_positive_requires_matching_memory_and_utilization(self):
        p=m['device_buffer_and_layers']('load_tensors: offloaded 25/25 layers to GPU\nload_tensors: CUDA0 model buffer size = 244.50 MiB')
        r={'real_inference':True,'driver_mapped':True,'placement':p,'resident_process_gpu_memory_mib':380,'baseline_process_gpu_memory_mib':46,'sm_utilization_samples':[0,12]}
        m['check_arm']('gpu',r,True)
        for key,bad in [('resident_process_gpu_memory_mib',None),('sm_utilization_samples',[0]),('driver_mapped',False),('real_inference',False)]:
            with self.subTest(key=key),self.assertRaises(ValueError):m['check_arm']('gpu',{**r,key:bad},True)
        m['compare_control']({'resident_process_gpu_memory_mib':60},r)
        with self.assertRaises(ValueError):m['compare_control']({'resident_process_gpu_memory_mib':400},r)

    def test_pid_device_filter_and_unavailable(self):
        uuid='GPU-00000000-0000-0000-0000-000000000001'
        text=f'111, {uuid}, 999\n222, GPU-other, 777\n222, {uuid}, 303'
        self.assertEqual(m['memory_for_pid'](text,222,uuid),303)
        self.assertIsNone(m['memory_for_pid'](text,444,uuid))
        with self.assertRaises(ValueError):m['memory_for_pid'](f'222, {uuid}, N/A',222,uuid)
        with self.assertRaises(ValueError):m['memory_for_pid'](f'222, {uuid}, 1\n222, {uuid}, 2',222,uuid)
        self.assertEqual(m['sm_for_pid']('# gpu pid type sm mem\n0 111 C 99 90\n1 222 C 100 10\n0 222 C - -\n0 222 C 34 10',222,0),[34])

    def test_selected_ada_or_blackwell_device_and_mig_boundary(self):
        uuid='GPU-00000000-0000-0000-0000-000000000001'
        device_info=m['device_info']
        def check(cc, mig, expected):
            def query(args):
                self.assertIn('mig.mode.current', args[2])
                self.assertEqual(args[:2], ['-i',uuid])
                return f'{uuid}, 0, NVIDIA test, {cc}, 580.95.05, 24576, {mig}\n'
            with patch.dict(device_info.__globals__, {'smi':query}):
                return device_info(uuid,expected)
        for cc,mig in [('8.9','[N/A]'),('8.9','Disabled'),('10.0','Disabled'),('10.3','Disabled')]:
            with self.subTest(cc=cc,mig=mig):
                observed=check(cc,mig,cc)
                self.assertEqual(observed['compute_capability'],cc)
                self.assertEqual(observed['mig_mode'],mig)
                self.assertNotIn(uuid,str(observed))
        for cc,mig,expected in [('8.9','Enabled','8.9'),('10.0','N/A','10.0'),('10.3','Enabled','10.3'),('8.9','[N/A]','10.0'),('8.6','Disabled','8.6')]:
            with self.subTest(cc=cc,mig=mig,expected=expected),self.assertRaises(ValueError):
                check(cc,mig,expected)

    def test_missing_or_ambiguous_backend_evidence(self):
        for log in ['', 'load_tensors: CUDA0 model buffer size = 244.5 MiB', 'offloaded 26/25 layers to GPU','offloaded 0/25 layers to GPU\noffloaded 25/25 layers to GPU']:
            with self.subTest(log=log),self.assertRaises(ValueError):m['device_buffer_and_layers'](log)


if __name__=='__main__':unittest.main()
